# Space storage and confidentiality

End-to-end encryption is the default on new installations and on upgrade.
A **plaintext** space lets the operator, anyone with access to the underlying
storage and anyone with a readable backup see file names, bytes, metadata,
history and application records. It still requires authentication, grants,
HTTPS and signed writes. A plaintext space does not make a bucket public.

Use a different space for data with a different confidentiality requirement.
Changing an operator default never reinterprets existing data. A mounted
subtree always inherits its signed parent profile. A file moved between
profiles must be read and explicitly copied into the target by an authorized
client. Resolve conflicts, verify the destination and retain the source until
the owner accepts the result.

## Operator defaults

| Variable | On upgrade | Meaning |
| --- | --- | --- |
| `FSYNC_ALLOW_E2EE` | `true` | Permit creation of encrypted roots |
| `FSYNC_ALLOW_PLAINTEXT` | `false` | Permit creation of readable roots |
| `FSYNC_HOME_CONFIDENTIALITY` | `e2ee` | Suggest `e2ee` or `plaintext` for a new home |
| `FSYNC_PLAINTEXT_LOGIN` | `false` | Permit OIDC enrollment for readable spaces without primary key approval |

The server rejects a forbidden default or plaintext enrollment without the
plaintext creation policy. Both Drive and the standalone API read these
settings. Existing spaces retain their memberships. Removing a creation
permission does not remove data or current access. The discovery document
advertises the policy in `spaces`. An absent policy means encrypted defaults.
The discovery document is advisory. Clients must select a profile explicitly
and enforce the authenticated profile on lookup.

For example, on a **disposable** installation with private object storage
configured according to [the S3 guide](object-storage.md), enable both
profiles and choose a readable home.

```sh
export FSYNC_ALLOW_PLAINTEXT=true
export FSYNC_PLAINTEXT_LOGIN=true
export FSYNC_HOME_CONFIDENTIALITY=plaintext
```

A managed pool stores immutable containers, including manifests and revisions.
An S3 reader can reconstruct plaintext files from them. A file is generally
spread across multiple objects. A managed prefix is exclusively owned by Sync.

## Named storage pools

Set `FSYNC_STORAGE_FILE` to a private TOML file on each API replica. An
omitted assignment uses the original object store. Existing spaces retain
their original assignment. The example uses a private S3 prefix for new
readable spaces and a separate NFS export for encrypted spaces.

```toml
[defaults]
plaintext = { pool = "cloud", layout = "managed" }
e2ee = { pool = "nas" }

[pools.cloud]
driver = "s3"
[pools.cloud.config]
bucket = "my-drive"
prefix = "sync/managed"
region = "us-east-1"
access_key_id_file = "/run/secrets/key-id"
secret_access_key_file = "/run/secrets/key-secret"

[pools.nas]
driver = "filesystem"
mount = "nfs"
root = "/mnt/nas/managed"

[tenants.studio]
accounts = ["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
[tenants.studio.defaults]
e2ee = { pool = "cloud" }

[users."aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
plaintext = { pool = "nas" }
```

Use lowercase hex Sync account IDs. The server applies the installation,
tenant and user defaults in that order, one field at a time. A user can
belong to one tenant. An optional `home` field suggests a profile for a
new home. Global creation and enrollment limits still apply. Granting a
folder creates a child space with its parent's pool. Objects already shared
with the parent keep the original reference.

Use a **new, empty, private** directory or S3 prefix for each pool. Back up
the database and all pool roots together, including their volume markers.
Keep the same configuration on every replica. Start every replica with
support for placements before enabling this option. Older servers cannot
interpret the new locations. Older clients can still use E2EE unchanged.
A missing or replaced storage root fails checks. Never delete a marker,
rename a pool or point an existing name at a different location.

Filesystem pools require Linux. Choose `mount = "local"`, `"nfs"` or `"smb"`
for a directory on the corresponding mount. Local directories require a
single API process. The filesystem must honor exclusive create, coherent
reads and durable file and directory sync. An S3 pool uses the same settings
as the [object store](object-storage.md), including conditional create.
Provider credentials and physical paths stay on the API host. Readiness
checks include all configured pools. Test the exact mount or object-store
implementation with disposable data before entrusting it with real data.

### Deployment paths

The [Compose overlays](../deploy/compose/README.md#choose-how-new-spaces-are-stored)
and [Helm values](../charts/sync/README.md#space-policy-and-named-pools)
use the same paths. For the example above, set these three fields in
`pools.toml`.

| TOML section | Field | Path inside the API |
| --- | --- | --- |
| `pools.cloud.config` | `access_key_id_file` | `/run/credentials/pools/pool-key-id` |
| `pools.cloud.config` | `secret_access_key_file` | `/run/credentials/pools/pool-key-secret` |
| `pools.nas` | `root` | `/pools/archive/managed` |

For the filesystem example mount a dedicated share at `/pools/archive`
and pre-create an empty private `managed` subdirectory writable by UID
10001. Match `mount` to the actual filesystem. The directory must be
present when the API starts. Keep imported folders separate from private
objects and never expose credential files to other applications. With more
than one API, use a shared mount and the same configuration everywhere.
Check the rendered API volume list when combining overlays.

For named storage only, no readable policy is required. Declare encrypted
placements and omit the plaintext default. For readable spaces using only
the original store, no pool configuration is required.

## Native files

Set `layout = "native"` on a named pool assignment, or choose **Native**
in Sync admin. Managed storage remains the durable source of signed
revisions, including versions, conflicts and Trash. Native publication
adds a second copy for external applications. Budget for that copy and
the largest file a worker needs to stage. The account quota measures Sync
objects and history. Monitor the physical volume separately.

For a server-readable S3 home, enable the three policy options above, use
the S3 pool configuration above and change the corresponding default.

```toml
[defaults]
plaintext = { pool = "cloud", layout = "native" }
e2ee = { pool = "nas", layout = "managed" }
```

For a new tree, expose only the `spaces/<space-id>/files/` subtree to other
applications. Keep everything else private, including the object store,
publication journal, volume markers, directory records and API scratch
directory. The API has to be able to list and read the full space prefix.
Do not grant anonymous access. A bucket or mount writer can change files
independently of any Drive permissions.

### Server-readable spaces

Open **External files → Review access** in Drive on a device with the
owner's primary key. Approval registers a separate writer for that space
with access to history. External creates, replacements, renames and removals
enter the signed log through this writer. Use **Service accounts** to
revoke access. A replacement must be approved explicitly. An OIDC-only
device can keep using normal files without receiving the primary key.

An upload to `Reports/April.pdf` publishes the original PDF bytes to the
same relative path. Sync tracks stable IDs and observed revisions, compares
the last published state with both sides, and retains competing edits.
A second complete scan and an independent absence check are required to
move a missing file to Trash. A lost mount, replaced root or incomplete
listing stops publication. Restore the original storage and check the
last published revision before resuming outside writers. Stop outside
writers for backup or relocation. A legitimate bulk deletion by another
application is still a deletion.

### Attach an existing directory or S3 prefix

1. Back up the source. Stop external writers for the initial import. For
   an existing server library, check its migration blockers first. Never
   let two publishers manage the same files.
2. Create an empty, unshared top-level **server-readable** space assigned
   to a native pool. Leave external access off. Copy the account and space
   IDs from the account in Sync Admin. The operator selects the exact
   existing directory or prefix, and gives it a recognizable label.
3. Add an entry to `FSYNC_STORAGE_FILE` on every API replica. For example,
   the `nas` pool might keep its private objects in `/mnt/nas/sync-store`.

```toml
[imports.1234567890abcdef1234567890abcdef]
name = "Studio archive"
owner = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
pool = "nas"
root = "/mnt/nas/studio"
```

For S3, select the named S3 pool and use a prefix such as
`root = "studio/archive"` in the same bucket. Omit the bucket name,
leading and trailing slashes. Grant the service list, read and conditional
write access to that prefix as well as its private storage. A filesystem
directory must already exist on the same mount as the private pool to
support atomic moves. Keep it separate from private storage, credentials,
server data, other imports and any legacy library. Avoid aliases including
bind mounts. Do not grant the service any unnecessary filesystem access.

4. Restart with the new settings. On the primary device open **External
   files → Review import**. Check the label, target, counts and byte
   total. Select **Import and allow access**. Wait for **Published**
   and verify a sample before resuming outside writers.

The signed request includes a digest of the reviewed paths and provider
revisions. The owner sees totals and the configured label. Host paths and
credentials stay on the server. A different listing before the first pass
requires a fresh review. The service registers as a writer, imports the
current files into Sync history and uses the original directory or prefix
for ongoing two-way sync. Allow space and quota for both the original files
and Sync history. This copies current file contents, not pre-existing
versions, permissions, links or other application metadata.

Keep the mapping on restart. Losing it stops startup. A changed directory
identity pauses the publisher. To retire an approved source, first use
**Disconnect and move** in Sync Admin, then remove its import entry before
restarting. The original files remain in place.

### Encrypted spaces

A current owner, admin or writer supplies an inventory of opaque tags and
version IDs from the verified tree. A connected client with this feature
is needed to publish a new encrypted head. No machine key is issued.
Each regular file is represented by one `<tag>.fsync` object, without its
name or parent path. Copying or backing up those objects is supported.
Edit through an authorized client. Unknown modifications to an existing
protected object stop replacement. Keep the damaged copy and restore the
correct object. Retain the original Sync metadata and account keys for
recovery.

Both native layouts leave collaborative records, application streams and
SQLite changes in Sync. Editing a regular database file outside Drive
creates a file revision. Use the SQLite SDK for row-level reconciliation.

### Publication and limits

A completed Sync write means its immutable bytes and revision are
recoverable. A worker publishes afterward. Disk readers see an atomic
rename and object-store readers see a conditional PUT. Neither guarantees
atomic visibility of a multi-file operation. **External files** or
**Protected files** shows the durable head, the last completely published
revision and the last check. Publication is independent of an offline
device's pending writes. Workers normally recheck an active tree every five
seconds. A failed check schedules a retry. A renewable two-minute lease
limits a publication pass to one API worker per space. A pass that
finishes behind a newer head schedules a follow-up immediately.

The plaintext writer retains its replica and pending operations. It
streams verified bytes from the immutable store without retaining a
second download cache. Up to eight independent files of at most 1 MiB
are staged concurrently. Larger files stream individually. External
imports can group up to 64 new siblings and 8 MiB in one operation.
Replacements use their own base revisions. An unchanged full listing
can skip reopening the replica only when its last successful scan,
mount identity, permission checks and Sync head still agree.

The filesystem must support descriptor-relative operations, consistent
listings, exclusive locks, durable renames and stable file identities.
Native S3 additionally verifies conditional create, replace and delete
against disposable probe objects. Single-part native PUTs have a 5 GiB
limit including the protected envelope. Reject unsupported providers or
use a managed layout. Scans currently keep a directory inventory in
memory. Measure large directories on the intended hardware.

## Moving a space

In **Sync admin → Users**, open the owner and find **Space storage**.
Each row shows the namespace, stable space ID, profile and pool. **Storage
defaults** overrides selected fields for future spaces. A stale form is
rejected if another administrator saved a change first. The audit log
records the operator and the affected account.

1. Choose an existing space and select **Measure usage** for an inventory.
   This counts staged objects and history. Account quota also includes
   log and keyring bytes. An inventory is a measurement taken over time.
2. Select a pool and layout, then **Review move**. Check the estimate and that
   both pools have adequate headroom. The review copies no bytes.
3. **Start move** changes the assignment for new uploads. Old objects
   stay readable. Sync checks each source and reads back the entire new
   generation before switching the reference in metadata. The same
   transaction records progress and schedules retirement of the old key.
   The signed profile, IDs and permissions stay the same. Referenced
   chunks belonging to a different space stay there.
4. **Pause move** stops background copying while new writes continue
   at the destination. **Resume move** retries a failed page after repair.
   After a crash another worker can take over an expired five-minute lease.
   A failed check leaves the live generation alone. To reverse a completed
   move, review a new move back to the original named pool.

Switching layouts within a named pool transfers zero managed objects.
Moving from native storage requires **Disconnect and move**. Check both
revisions and all outside edits first. The old externally visible files and
their permissions remain in place. Archive them separately. The destination
has a fresh publication history and a server-readable destination needs
owner approval. Revoke the old service account if retiring it.

The operation requires enabled workers. A copied generation is retained at
its original location for seven days before automatic cleanup. Preserve the
entire set for any older backup. Keep registered pools configured and available
even after a move. The original default store can be a source. Destinations
must be named pools. For an account migrating from an unconfigured server,
first add an empty pool without assigning any defaults.

## Backing up and restoring named pools

Back up the deployment as one recovery point. The single-volume Compose
and Helm helpers check the deployment for named pools or legacy libraries
and refuse an incomplete backup. They also check the PostgreSQL registry
for extra pools, even when the deployment settings were lost. Keep an
inventory of every external path. A missing configuration cannot identify
an unregistered legacy directory.

1. Pause client writes, storage moves and external writers. Wait until each
   native space shows a completed publication at its current revision. Stop
   **all** API replicas between scans. Keep outside applications stopped.
2. Save the metadata database, the original object store, every registered
   pool and every imported tree, including hidden files and volume markers.
   Include old generations retained during moves. Save configuration, keys
   and credentials separately. Protect plaintext backups accordingly.
3. Restore into an isolated deployment at the same configured paths and
   prefixes. Preserve permissions and the original pool markers. Restore
   the data directory, including its lock file. Keep all writers stopped.
4. With the same server configuration, check each published native space
   individually. Use its stable ID from **Sync admin → Users**.

   ```sh
   drive --data /data verify-native-restore --space "$space"
   ```

   Review the pool, revision, file and folder counts and byte total. The
   check reads every published file, compares the full tree with the
   database inventory and checks for changes during the scan. Allow time
   and temporary space for the largest file. A missing or extra entry, a
   changed digest, a pending publication or a mismatched configuration
   fails the check. Recover a matching pair before resuming service.
5. A filesystem restore can assign a new identity to the directory. Only
   if the review reports `rebind_required` and matches the expected backup,
   approve that exact review with its fingerprint. This repeats the check
   and updates the space's directory identity. It cannot replace a pool
   marker, authorize a different import or accept a changed tree.

   ```sh
   drive --data /data verify-native-restore --space "$space" --confirm "$fingerprint"
   ```

6. Test a cold client against the isolated restore. Check current files,
   older revisions, Trash and at least one new publication in each layout.
   The offline check covers the published projection. A successful review
   alone does not establish the integrity of retained history, private
   chunks or client recovery keys. Reopen access only after verifying them.

## Application API

Call `sync.space_policy()?` before presenting the choice. A host that implements
the plaintext sign-in option calls `sync.sign_in_plaintext().await?` with its
OIDC token source configured. A fully enrolled client can also opt into the
same readable spaces with `sync.request_plaintext_access().await?`.

```rust
use fsync_client::{Confidentiality, Error, Space, Sync};

async fn readable_home(sync: &Sync) -> Result<Space, Error> {
    sync.sign_in_plaintext().await?;
    let home = sync.home("My Drive", Confidentiality::Plaintext).await?;
    assert_eq!(home.confidentiality()?, Confidentiality::Plaintext);
    Ok(home)
}
```

Use `create_space_with_confidentiality` for a distinct root. Existing
`space(name)` calls retain the application's default from `SyncPolicy`, which
defaults to E2EE. A name collision with a different profile returns an error.
Use verified IDs when showing known spaces. A missing `SpaceInfo.confidentiality`
means the client has yet to verify the keyring.

On the first device the pending recovery ceremony stays local. A user can
save and confirm it to enable an encrypted vault. A new OIDC device receives
no primary account key. To open an existing vault, use conventional device
approval or recovery with the user's master key. Losing the last primary
device before saving its recovery key can prevent future access to that
primary identity. Plaintext sign-in alone cannot restore it.

Rust exposes `space.storage_status()` and `space.enable_native()`. Browser
applications call `space.storageStatus()` and `space.enableNative()`. Obtain
explicit owner consent before enabling an external writer. When status
includes `import`, show the result of `space.review_native()` or
`space.reviewNative()` and pass that same plan to `space.adopt_native(plan)`
or `space.adoptNative(plan)` only after approval. Use
`node.protected_filename()` and `node.read_protected_to()` in Rust to verify
and open a protected copy using a locally synchronized client. Write to a
temporary destination and publish it only after successful verification.

## Wire extension to Draft 0.3

* A five-field genesis is E2EE. For a readable space the signed genesis
  gains exactly one field, the text key `confidentiality` with text value
  `plaintext`, in canonical FS-CBOR order. The full signed entry determines
  the space ID. An explicit `e2ee`, null, unknown value or duplicate field
  is invalid. Existing encrypted genesis and snapshot bytes remain unchanged.
  The reserved final slot of the keyring state snapshot is null for E2EE
  and text `plaintext` for the extension.
* Verify the chain, keyring, batch, signatures, sequence and commitments in
  both profiles. Select the decoder using the verified genesis alone. The
  clear op uses the same envelope with a zero 24-byte nonce. Its `ct` holds
  the 16 ASCII bytes `fsync-plain-op-1` and the canonical padded payload.
  Reject any other nonce, prefix, type or padding. Encrypted spaces continue
  to use the original AEAD. Never retry a failed verification as plaintext.
* A readable object's committed bytes are version byte 2, a one-byte kind,
  a little-endian 32-bit payload length, a 16-byte originating space ID, the
  payload and zero padding to the usual container size. Kinds 1 through 6
  denote file data, root manifest, continuation, tree page, document snapshot
  and checkpoint. The existing chunk ID covers the entire container.
  Reserved chunk key and nonce slots are zero. Verify the origin, kind,
  length, padding and commitment before using the bytes. An authorized copy
  within the profile may reference the original immutable manifest.
* The payload of a readable manifest or continuation is a little-endian
  32-bit CBOR length, the canonical manifest bytes and the 32-byte digest
  of each referenced data segment in order. Each digest covers the full
  physical segment, including any framing and padding. Append a fresh public
  32-byte random revision ID to each root manifest, after all segment
  digests. This gives identical writes independent upload receipts while
  retaining shared data chunks and continuations. A data list has at
  most 1,800 references before continuation. Check the manifest commitment
  before verifying a range. Require all expected digests and no trailing bytes.
* Servers may advertise `limits.edge_batch` to accept
  `POST /v1/spaces/{space_id}/manifests/edges` from a writer session.
  Send `items` in order, each with a distinct `manifest_id`, the complete
  `chunk_ids` list and its `edges_hash`. Register 1 to 24 manifests and up
  to 256 references per request, respecting the advertised batch and slice
  limits. This is equivalent to an offset-zero final slice per manifest.
  Either every registration commits or the entire request rolls back.
  Response `items` are the usual `state` and `received` pairs in input order.
  A lost response can be replayed by content. With no advertised limit, use
  the individual routes. Both profiles use the same registration rules.
* `POST /v1/me/plaintext` has an empty body, requires an authenticated person
  session and an idempotency key, and grants only the calling device.
  The returned account, device, key and issuer IDs are checked against
  the verified account chain. The service signer is identified by
  `org.fsync.plaintext.enrollment.v1` and its dedicated key is non-primary,
  non-recoverable and labelled with that role. A primary key or recovery
  credential is never sent to the signer. The server retains only its
  signing credential and the dedicated plaintext account key in the paired
  metadata backup. The signer cannot open a session. Removing or disabling
  it stops new grants. Removing a device invalidates its access, without
  erasing copies of readable data it already downloaded.
* Membership creation, invite completion and rotation must reject a
  plaintext enrollment key for an E2EE space before wrapping any keys.
  Both clients and servers enforce this rule. A device's existing approval
  and recovery flows for encrypted spaces are unchanged.

[Operation fixture](../testvectors/encoding.json) includes
`plaintext_operation`. [Storage fixtures](../testvectors/plaintext-storage.json)
cover exact containers and segment boundaries.

## Reproducing checks

Run from a full checkout with the Rust toolchain. The matrix additionally
uses Docker, Python and boto3 for disposable PostgreSQL and RustFS instances.

```sh
cargo test --locked -p fsync-e2e --test e2e
FSYNC_TEST_PROFILE=plaintext cargo test --locked -p fsync-e2e --test e2e
python3 scripts/test-storage.py
scripts/test-storage-compat.sh
```

Use the [browser comparison](impl/benchmarks/space-transfers.md) to measure
peer visibility, save time, native publication and stored bytes for all
four combinations of confidentiality and layout.

The compatibility check builds the actual client at `9edf80f`, exchanges
edits with an updated client against a temporary local server and verifies
that the old client refuses to read or write an unsupported space even
when it holds the same membership key. It requires that commit in local
history. Test credentials and storage are temporary.

### Publication crash and paired restore

With the combined web build, Chromium, Playwright, Docker and boto3, run
`python3 scripts/test-space-recovery.py --bin target/release/drive`.
The script starts two API processes, a temporary PostgreSQL 19 instance
and a RustFS bucket on loopback. It pauses one response after the bucket
accepts a file and stops the publisher before it can record the receipt.
The other process must reconcile that file exactly once and accept an
independent external write.

The drill stops both servers, dumps the database, copies the bucket and
restores the pair into a fresh database and the emptied bucket. It checks
both native spaces with the offline verifier and starts with empty writer
caches. A new external write must reach the original browser. A second,
newly approved browser must download matching bytes from the readable
home and the encrypted vault.

In a local run the replacement became leader in 1.9 seconds. The external
write arrived after 124 seconds, including the interrupted publication's
two-minute lease. The small fixture contained 15 objects. These numbers
measure the test scenario only. Plan a recovery drill with your own data
volume and service deadlines.

To test sign-in, file access and live updates during an API handoff,
run the shorter browser drill once per home profile. Each run starts
a new database, bucket and pair of API instances.

```sh
python3 scripts/test-space-recovery.py --handoff e2ee
python3 scripts/test-space-recovery.py --handoff plaintext
```

### Desktop and external writer demo

With the same prerequisites, run `python3 scripts/demo-space-storage.py`
on macOS or Linux. On a Mac, the following variant runs the signed helper
from the app bundle. It does not register a Finder location, use the login
Keychain or need a production account.

```sh
./macOS/build.sh
python3 scripts/demo-space-storage.py \
  --desktop macOS/build/Drive.app/Contents/Helpers/drive-desktop
```

The script builds Drive, starts a fresh RustFS container on loopback and
creates a disposable user. Only the test harness and the server receive
bucket credentials. The desktop signs in through Drive, recovers its
keys and opens a protected document. The test lists the vault's S3 keys,
checks the stored bytes for the sample name and text, and independently
verifies and opens the protected representation.

The test kills the API, edits `Reports/April.txt` in the offline folder and
quits the desktop with the edit still queued. A second writer changes that
key directly in S3. The API restarts and imports the change before the
desktop reconnects. The desktop downloads both competing versions from
history, compares their bytes and restores its own edit. The test reads
back the ordinary key, the offline copy and the SDK result, then repeats
the entire conflict and recovery cycle. A passing run prints both passes
and exits successfully. The container, network and temporary files are
removed on exit.

### Conformance results

[Recorded cases](impl/benchmarks/storage-conformance.csv) cover both
confidentiality profiles on a single Linux API. Each row below includes
both managed and native layouts. Local disk and S3 also cover the original
default managed store.

| Metadata | Local disk | RustFS 1.1.0 | NFS 4.2 | SMB 3.1.1 |
| --- | --- | --- | --- | --- |
| SQLite | 6 passed | 6 passed | 4 passed | 4 passed |
| PostgreSQL 19 | 6 passed | 6 passed | 4 passed | 4 passed |
| FoundationDB 7.4.8 | 6 passed | 6 passed | 4 passed | 4 passed |

The local and S3 runs used a temporary database and private RustFS prefixes.
The 24 mount cases ran the same Rust tests inside a KVM guest with Linux
6.18, a kernel NFS server, and Samba with an authenticated, sealed SMB
mount. SQLite metadata stayed on local disk. The mount tests exercise real
filesystem calls on loopback. WAN interruptions, physical NAS failover,
other S3 providers and petabyte-scale loads are untested by this matrix.

To repeat the full matrix, provide empty test directories on actual mounts,
the FoundationDB C client at build and runtime, and `fdbserver` and `fdbcli`
on PATH. Only run against disposable storage. The script uses a fresh
temporary directory inside each mount, a separate PostgreSQL database
for each case and a random prefix in a temporary FoundationDB instance.
Omit optional flags to mark their combinations as untested.

```sh
python3 scripts/test-storage.py --foundationdb \
  --nfs /mnt/test-nfs --smb /mnt/test-smb --report /tmp/results.csv
```
