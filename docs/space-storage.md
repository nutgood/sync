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
folder normally creates a child space with its parent's pool. Imported
folders must stay on the original mount. Objects already shared
with the parent keep the original reference.

Use a **new, empty, private** directory or S3 prefix for each pool. Back up
the database and all pool roots together, including their volume markers.
Keep the same configuration on every replica. Start every replica with
support for placements before enabling this option. Older servers cannot
interpret the new locations. Older clients can still use E2EE unchanged.
A missing or replaced storage root fails checks. Never delete a marker,
rename a pool or point an existing name at a different location. The one
exception is a pool whose very first attachment failed, for example because
of a mistyped path. Correct its location and restart.

Filesystem pools require Linux. Choose `mount = "local"`, `"nfs"` or `"smb"`
for a directory on the corresponding mount. Local directories require a
single API process. The filesystem must honor exclusive create, coherent
reads and durable file and directory sync. An S3 pool uses the same settings
as the [object store](object-storage.md), including conditional create.
Provider credentials and physical paths stay on the API host. Test the exact
mount or object-store implementation with disposable data before entrusting
it with real data.

### When a pool is offline

A named pool can fail without stopping the server. Each API process checks
its pools every 15 seconds, or every five seconds after a failure.

- Spaces on that pool return a retryable error. Clients keep their pending
  changes. Native publication reports a storage error and retries. Spaces on
  the default store and on other pools keep working.
- Sync never writes to the directory left behind by a missing mount. It
  requires the configured mount type and the volume marker each time.
- The server can restart during the outage. It uses the pool again once the
  original volume returns, with no further restart.
- `/readyz` covers the default store and the database. It stays ready during
  a pool outage, even if the pool is the default for new spaces or only one
  replica has lost its mount. Alert on
  [`fsync_storage_pools`](monitoring.md#read-the-measurements) and check the
  server log for the name of the pool. Sync Admin marks the pool as offline.

Resume a storage move by hand if it failed during the outage. A new pool
still has to attach successfully before the server starts. Startup also stops
for a changed location, a symlink, overlapping paths, invalid settings or a
missing configuration for a registered pool.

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
present when the API first attaches the pool. Keep imported folders separate from private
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
applications. The path differs for a space that [returns to the
pool](#moving-a-space). Keep everything else private, including the object store,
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

Each API host keeps a private cache for this writer under
`native-replicas` in its data directory. At startup and every six hours
the native worker checks these caches in small batches. It removes idle
copies after a space leaves native storage, the owner deletes the space
or the writer is replaced or revoked. Busy caches wait for a later check.
This cleanup never removes files from a pool or a shared mount.

An upload to `Reports/April.pdf` publishes the original PDF bytes to the
same relative path. Sync tracks stable IDs and observed revisions, compares
the last published state with both sides, and retains competing edits.
Before a file becomes visible, Sync records the planned version and a
fingerprint of the bytes. If it loses the reply, it checks the file on the next scan.
A match lets Sync finish the write even if someone has since renamed or
deleted it in Drive. If the bytes differ, Sync uses the last confirmed
version to check for competing edits and keeps both versions when needed.
If two people independently create different files at the same path,
the Drive file keeps its name. Sync adds `(external copy …)` to the
outside copy, before its extension. Long names may be shortened.

Sync checks twice before moving a missing item to Trash. It needs two
complete scans and a separate check at the original path. This also
applies when an outside application replaces a file with a folder or a
folder with a file. If someone edited the original in Drive or the folder
holds a document or shared folder, Sync keeps both sides and reports the
conflict. Move one item to a different path to keep both. Unrelated changes
continue to sync.

In S3, a folder may exist only because it contains a file. When
you remove the last file in Drive, Sync saves a private directory record
so the empty folder stays in Drive. If you later upload a file at that
exact key, Sync checks both listings again before removing its private
record. A public folder marker (a key ending in `/`) or any remaining child
keeps the folder in use. Sync reports the collision and leaves both sides
alone.

Drive documents and separately shared folders never appear in the tree.
If someone removes a folder that still holds one, Sync moves the missing
files to Trash and creates the folder again. A lost mount, a replaced root
or a failed bucket listing stops publication. Restore the original storage
and check the last published revision before resuming outside writers. Stop outside
writers for backup or relocation. A legitimate bulk deletion by another
application is still a deletion.

Some items can't sync. Examples are links, special files, files the
service user can't read, a log that is always being written, and names that
only one side allows. Sync leaves such an item alone on both sides and never
treats it, its parent folders or its contents as deleted. If an item is
renamed in Drive to a name the volume can't hold, the earlier external copy
stays. Everything else keeps syncing. The owner sees up to 20 affected paths
under **External files**, and the operator sees them in Sync Admin. Other
members only see that something needs attention. A first import still needs a
complete listing, so fix these items before you review it.

An outside change that doesn't fit in the owner's quota is listed the same
way. Before reading a new file of 1 MiB or more, Sync compares its size with
the space left after reservations. Once it knows the remaining space, it
checks smaller files too. A file also needs room for padding and a list of
its chunks (the manifest). If a new file fails this check, Sync skips new
files of that size or larger for the rest of the scan.

Sync checks each edit separately. It can reuse unchanged chunks even when
there isn't room for a second copy. Before sending a large upload, Sync
checks how many bytes are missing, including its manifest.

Both copies stay as they are after a refusal. Smaller files, deletions,
renames and changes from Drive can still sync. Free up space or raise the
quota and Sync will try again. If another writer takes the remaining space
during an upload, chunks already sent may count against the quota until
Sync reuses them or collects them after seven days.

On storage that ignores case, a new spelling of a name keeps the item and its
history, whichever side changed it. To apply a spelling from Drive, Sync moves
the item through its private staging directory, so the path is briefly
missing. If both sides pick a different spelling, the one from Drive wins.
Drive can hold `Report.txt` beside `report.txt`, but such a volume can't. Sync
publishes one of them and reports the other until you rename it. It never
replaces one with the other.

Sync follows an outside rename by the file's identity on disk. It records that
identity before a new file becomes visible. If the server stops during a write
and someone renames the file or its folder, Sync checks the identity and bytes
before recovering the write. A second file with the same contents keeps its
own history.

Some NFS and SMB mounts don't report creation times and can give the identity of a deleted
file to a new one. There Sync only follows a file whose size, mode and
modification time still match, and a folder that was empty or still holds one
of its files. On those mounts, if you rename a file and edit it before the
next scan, the earlier file goes to Trash with its history and the new name
becomes a separate item.

### Share a mounted folder with everyone

You can give everyone on a Sync server access to the same folder, including
people who join later. For example, mount an NFS export at `/mnt/team`
and open its files in Drive. Other apps can keep using the same paths.
Edits go both ways. Each user signs in with their own account.

Share the whole imported space. Splitting out a single file or folder would
remove its path from the mount, so Sync refuses that operation. To share
one item, copy it into another space and share the copy. The copy has its
own history. If an older release already created a separate share under an
import, publication pauses to protect the original files. Check the separate
space in Drive and back up both copies before reconnecting the folder.

Sync reads and writes the mount as its service user. Drive permissions
apply to the whole space. They do not reflect individual file permissions
on the NAS. Other programs still use the NAS permissions. Keep files with
different audiences on separate mounts or in separate import folders.

**Check who can sign up first.** On a server with open registration, anyone
who can create an account can get this access. The grant covers the whole
space, including its history and future files. Use a dedicated space. Keep
personal files in a different space.

#### Set up the mount

1. Back up the folder. Pause outside writers until the first import finishes.
   Mount it on the Linux API host. Sync uses an existing mount. It never
   takes a network address or mount credentials in the browser. Give the
   service user read and write access to the tree, even for a view-only
   audience. Keep the API data, private pool and credentials outside it.
2. As the service user, run this once on the mounted directory.

   ```sh
   drive prepare-native-source --mount nfs /mnt/team
   ```

   The command checks the filesystem type and creates a private
   `.sync-staging` directory with mode `0700` and a volume marker.
   This lets Sync replace files by renaming them on the same filesystem.
   Keep this directory private and include it in backups. Sync excludes it
   from the import. If an unrelated directory already has this name, setup
   stops. Repeating setup on a prepared source keeps the existing marker.

   Setup also checks that Sync can replace the files and add to the folders
   under the [permission rules](#permissions-on-the-mount). It stops at the
   first item that fails and names it. Existing files are only read. Fix the
   item and run the command again. A large tree can take a while.

3. Set `FSYNC_ALLOW_PLAINTEXT=true` and point `FSYNC_STORAGE_FILE` at a
   private TOML file. Here the private pool is an empty directory on local
   disk. It holds the managed copy, history and publication journal.
   Allow enough disk space and owner quota for the import.

   ```toml
   [defaults]
   plaintext = { pool = "archive", layout = "native" }

   [pools.archive]
   driver = "filesystem"
   mount = "local"
   root = "/var/lib/sync-archive"

   [sources.media]
   name = "Team files"
   pool = "archive"
   mount = "nfs"
   root = "/mnt/team"
   ```

   Use `nfs` for NFS, `smb` for SMB/CIFS, or `local` for another compatible
   filesystem, including a local bind mount. Use the same value in the
   command and the source. Test ownership, mode bits, durable directory
   sync and atomic rename on your mount. On SMB, ensure the client can
   present a service-owned directory with mode `0700`. Protect the staging
   directory on the file server as well. The private pool has its own
   mount type. For multiple API replicas both locations must be shared.
   For a directory on the **same mount** as the private pool, you can omit
   `mount` from the source and skip preparation. Sync then stages files in
   the private pool.

   On Linux, keep `serverino` enabled so the SMB client uses the file IDs
   from the server. For a share that ignores case, also use `nocase`.
   Otherwise, when another program looks up the same folder under two
   spellings, the client can stop using those IDs across the whole mount.
   Sync checks how the share spells folder names before looking up ASCII
   case changes such as `photos` to `Photos`. Test your own filenames on
   the mount, especially if they use other alphabets.

4. Start or restart the API with the same settings on each replica. A
   source that is missing, unprepared or on the wrong mount type is logged as
   unavailable. It cannot be reviewed or imported until these checks pass.
   Preparing or mounting it afterwards requires no further restart.
   Use a unique source ID such as `media` for each folder. Keep source
   paths separate and avoid aliases. You can also use a private S3 pool
   with a separate prefix as the source. In that case, leave out `mount`
   and use the [bucket rules below](#attach-an-existing-directory-or-s3-prefix).

#### Permissions on the mount

Sync keeps the owner, group, mode, ACL and user attributes of a file when it
publishes a new version. Setup and the import review stop if the service user
can't do that. Common causes:

- **Files owned by other NAS users.** An ordinary service user can't give a
  file to someone else. Run Sync with the right to change ownership on the
  mount, or let the file server map all access to one user. You can also
  change the owner. This lists the affected items:

  ```sh
  find /mnt/team ! -user "$(id -u)"
  ```

- **A shared group.** The service user must belong to the group of each file
  and of each folder with the setgid bit.
- **Inherited NFSv4 ACLs.** Sync can't reproduce these on a staged file. It
  refuses to add items to a folder with inheritable entries.
- **Setuid or setgid files, or files with capabilities.** Sync never
  replaces them.

The check tries one file for each combination of owner, group and mode. It
can miss a file with an unusual ACL or capability. The same problem can also
appear later, when another NAS user adds a file. Drive then lists the item and
the reason under **External files**. The original stays as it is, and an edit
made in Drive waits until the host fixes the access. Other items keep syncing.

New files and folders follow their parent. They get its group if the parent
has the setgid bit, its POSIX default ACL and its group access. They never
get access for everyone else, or more group access than the parent gives.

SMB servers can keep access rules that Linux doesn't show. New folders are
created in place, so the server applies its own inheritance. On a mount with
POSIX extensions such a folder starts with mode `0700`. Files are staged in
`.sync-staging` and can keep the rules of that directory. Use the same access
rules for the whole share.

#### Names left out of the import

Sync skips items with these names and everything inside them: `.nfs*`,
`.snapshot`, `.snapshots`, `#recycle`, `@eaDir`, `~$*`, `.~lock.*#` and
`.DS_Store`. The names are case-sensitive, and the list is fixed. The import
review lists how many items matched each rule. A skipped folder counts once.
They are not part of the file, folder and size totals. This applies to local, NFS and SMB folders, not
to S3.

Sync never deletes them. If you delete a folder in Drive that still contains
such items, the folder stays on the mount and is hidden from Drive. Sync
removes it once it is empty. It returns to Drive if someone adds another file.
If you replace the folder with a file in Drive, Sync tells you which folder
still holds hidden files. Move those items out of the folder or give the new
file a different name in Drive. Sync publishes files that you upload to
Drive under one of the skipped names and keeps them in sync.

Folders connected before this rule existed keep syncing all names. To apply
it, disconnect the folder and import it into a new space.

#### Containers

For containers, use the [Compose setup](../deploy/compose/README.md#import-a-mounted-folder)
or the [Helm example](../charts/sync/README.md#import-a-mounted-folder).
The [example TOML](../deploy/native-source.example.toml) uses the paths
inside those containers. The default home stays encrypted.

#### Import and share in Drive

1. **Owner** — Create a new top-level **server-readable** space on the native
   pool. Give it the name other users should see. Leave it empty and
   unshared. Under **External files → Review access**, expand **Import an
   existing folder instead** and copy the space ID for the admin.
2. **Admin** — In **Sync Admin → Users**, open the owner and choose the
   matching ID under **Space storage**. Under **Import a folder**, pick the
   source and set **Server sharing limit** to **Allow viewing** or **Allow
   viewing and editing**. Choose **Offer import to owner**. Each source can
   belong to one space at a time. You can withdraw the offer before approval.
3. **Owner** — On a device with your primary key, open **External files →
   Review import**. Check the name, file count, folder count and size.
   Choose **Import and allow access**. Wait for **Published** and check a
   few files. You can now resume outside writers. The import starts private.
4. **Owner** — Reopen **External files**. Under **Everyone on this server**,
   choose **Can view and download** or **Can edit and delete**. Confirm that
   this includes current and future users and select **Share with everyone**.
   Edits and deletions by a writer also change the originals on the mount.
5. **Other users** — Open the space in Drive's sidebar or under **Shared**.
   You don't need an invitation or a link. On a Mac, open the folder in
   Drive or in the Drive location in Finder. Files download on demand and
   stay out of the separate personal mirror. An individual permission
   takes priority over the server grant. Folders that became separate spaces
   keep their own access rules. Service accounts, anonymous visitors and
   devices without approved access get no rights from this grant.

**Stop sharing** in Drive by choosing **Off** and confirming. This removes
the server grant and rotates the space keys. The mount stays connected.
Existing individual grants and links still work. Removing an individual
permission while sharing is on can give that person the server-wide role.
People keep copies they have already downloaded.

**Pause access** in Sync Admin by lowering the limit below the owner's
grant. This suspends the whole grant. The owner can choose a lower role or
turn it off. Raising the limit again can restore a paused grant immediately.
The limit alone cannot create a grant. You can change it for an existing
import without restarting the API.

#### Large and slow folders

The review runs on the server and shows its progress. It continues if you
close the window, and opening it again joins the same check. **Stop checking**
ends it. Sync Admin shows the state of the check and why it failed, without
paths.

- A folder that changes while Sync lists it is listed again. If the source
  stops responding, the check starts over for about a minute before it fails.
- If the server restarts, an open review starts the check again from the
  beginning. Otherwise it starts when the owner next opens the review.
- A check that hangs on a mount can only stop once the mount answers. Until
  then a new check of the same space waits for about a minute, then reports
  that an earlier check is still stopping.
- A check that took at least 10 seconds is not repeated when the owner
  approves. Its result stays available for 15 minutes when they reopen the
  window. Faster checks run again right before approval.

The server always lists the source again before the first import. If anything
differs from the approved review, it imports nothing and asks for another
review. Pause outside writers from the review until the first import finishes.
A large folder is listed at least twice. Only the review shows its progress.

### Attach an existing directory or S3 prefix

If you already know the space and owner IDs, you can assign a source in
the configuration file instead of offering it through Sync Admin. Use one
assignment method for each directory.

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
directory must already exist. For a separate mount, follow the
[preparation steps](#set-up-the-mount) and add `mount = "nfs"`, `"smb"`
or `"local"` to the import entry. Keep it separate from private storage, credentials,
server data, other imports and any legacy library. Avoid aliases including
bind mounts. Do not grant the service any unnecessary filesystem access.

In a bucket, Sync treats an empty object whose key ends in a slash as a
folder. The AWS console and other S3 tools create these. Deleting or
moving such a folder in Drive also deletes that object. Sync ignores the
one for the import prefix itself. Keys with an empty, `.` or `..` part,
such as `reports//may.pdf`, and nonempty objects whose key ends in a slash
can't be files in Drive. Rename them before the import. If one appears
later, Sync lists it under **External files** and leaves it in place, while
other files continue.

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

For a fixed import the optional field `initial_server_access` sets the
operator limit at adoption. Its values are `"off"` (default), `"reader"` or
`"writer"`. The owner must still [choose to share in Drive](#import-and-share-in-drive).
After adoption change the limit in Sync Admin. Editing this field has no
effect on an existing grant.

Keep the mapping on restart. Losing it stops startup. A changed directory
identity pauses the publisher. To retire an approved source, first use
**Stop sharing with everyone** in Drive if that grant is present. Then
use **Disconnect and move** in Sync Admin. Remove any fixed import entry
before restarting. The original files remain in place. If the space itself
was deleted, its entry has no effect. The server logs a reminder to remove it.

### Encrypted spaces

A current owner, admin or writer supplies an inventory of opaque tags and
version IDs from the verified tree. A connected client with this feature
is needed to publish a new encrypted head. No machine key is issued.
The server can ask for this listing through `inventory_at` in a space
summary or a small write receipt. The client verifies the position and
head before sending any pages to `PUT /v1/spaces/{space_id}/storage/inventory`.
A retry after a lost receipt can carry the same request. The server
keeps asking for the list until it has every page for the current head.
Each regular file is represented by one `<tag>.fsync` object, without its
name or parent path. Copying or backing up those objects is supported.
Edit through an authorized client. Before it writes a file, Sync records
which bytes it expects to find after the write. If the server stops or
loses the reply, it can recognize either the previous copy or the new
one and finish the update. If it finds other contents, it leaves that
file alone and continues with the rest. Keep the damaged copy and restore
the correct object. Retain the original Sync metadata and account keys for
recovery.

Both native layouts leave collaborative records, application streams and
SQLite changes in Sync. Editing a regular database file outside Drive
creates a file revision. Use the SQLite SDK for row-level reconciliation.

### Publication and limits

A completed Sync write means its immutable bytes and revision are
recoverable. A worker publishes afterward. On disk, Sync moves a file
aside and checks it for outside edits before installing its replacement.
An app reading the mount directly can briefly see a missing path between
these steps. Retry the read before treating it as a deletion. If the
server stops between the steps, the next pass puts the file back. It
follows a folder that was renamed in the meantime, if the filesystem
reports creation times. Otherwise, or if the folder is gone, the file goes
into a new private folder named `Recovered-…` in the nearest remaining
folder. Check its permissions before you move the file. Object
stores use a conditional PUT. Files in a batch can appear at different
times.

**External files** or **Protected files** shows the durable head, the last completely published
revision and the last check. The published revision stays on record while a
later scan waits for some items. Publication is independent of an offline
device's pending writes. A renewable two-minute lease limits a publication
pass to one API worker per space. A pass that finishes behind a newer head
schedules a follow-up immediately.

The plaintext writer retains its replica. It drops changes that an earlier
pass left unsent, for example after a crash or while another server held
the lease, and compares the tree again. Its replica is rebuilt from the
server in that case. The writer streams verified bytes from the immutable
store without retaining a second download cache. Up to eight independent files of at most 1 MiB
are staged concurrently. Larger files stream individually. External
imports can group up to 64 new siblings and 8 MiB in one operation.
A pass loads the Sync directory once and then follows its own commits. It
loads it again after another client commits to the space during the pass.
Replacements use their own base revisions. An unchanged full listing
can skip reopening the replica only when its last conclusive scan,
mount identity, permission checks and Sync head still agree.

The filesystem must support descriptor-relative operations, consistent
listings, exclusive locks, durable renames and stable file identities.
Native S3 additionally verifies conditional create, replace and delete
against disposable probe objects. Single-part native PUTs have a 5 GiB
limit including the protected envelope. Reject unsupported providers or
use a managed layout. Scans currently keep a directory inventory in
memory. Measure large directories on the intended hardware.

#### When Sync checks a tree

A change in Sync starts a pass at once. Outside changes are found by listing
the whole tree. After finding a change, Sync checks again five seconds later.
Each check without a change doubles the pause, up to one minute. An outside
edit to a quiet tree can therefore take up to a minute to appear in Drive,
plus the time to list the tree. Set a different limit in the
[pool configuration](#named-storage-pools), from 5 to 86400 seconds:

```toml
[native]
scan_seconds = 300
```

A tree that takes long to list also waits four times as long as its last
listing took, at most one hour. This applies even with a shorter
`scan_seconds`. It keeps a bucket with a million objects from being listed
without a break. A failed check is retried after ten seconds, then less
often, up to once a minute.

A server process works on up to four spaces per volume at the same time. A
volume is a pool, or an import with its own `mount` setting. Eight passes
run at once in total. While these are busy, any volume without a running
pass can still start one, up to 16 in total. A mount that stops responding
or a long first import does not delay spaces on other volumes. Four such
passes on one volume do delay the other spaces on that same volume.

On shutdown, running passes stop before their next change and release their
space, so the next process continues at once. A pass that waits for an
unresponsive mount holds up shutdown for at most eight seconds. Its space
resumes when the lease expires, within two minutes of the last renewal.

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
3. **Start move** checks the destination again before switching new
   uploads. If the check fails, the current assignment stays in place.
   When the server marks a pool offline, leave the move dialog open.
   Admin checks the pool every five seconds while it waits. If a
   check fails, choose **Refresh pool status** to resume. Once the pool comes
   back, check the move and try again. Admin never repeats the move for
   you. If the review, saved files or published files change, you must
   confirm again before disconnecting a native folder.
   Old objects stay readable while their pool is available. Sync checks each source and reads back the entire new
   generation before switching the reference in metadata. The same
   transaction records progress and schedules retirement of the old key.
   The signed profile, IDs and permissions stay the same. Referenced
   chunks belonging to a different space stay there.
4. **Pause move** stops background copying while new writes continue
   at the destination. **Resume move** retries a failed page after repair.
   After a crash another worker can take over an expired five-minute lease.
   A failed check leaves the live generation alone.
5. If a move has paused or failed, choose **Move back** to review the
   return, then **Confirm move back**. Sync checks the previous pool and
   directs new uploads there immediately. It scans the space again to
   copy back any objects that moved, including new uploads. Files that
   depend on an offline pool stay unavailable until it returns. If the
   return stops, restore that connection and choose **Resume move**.
   For a completed move, review a new move to the original named pool.

Moving back always uses managed storage. It cannot reconnect an external
folder that someone may have changed. If the current layout is native,
check the folder and confirm disconnection before moving back. To publish
ordinary files again, review a separate move to the native layout.

Switching layouts within a named pool transfers zero managed objects.
Moving from native storage requires **Disconnect and move**. Check both
revisions and all outside edits first. The old externally visible files and
their permissions remain in place. Archive them separately. The destination
has a fresh publication history and a server-readable destination needs
owner approval. A space that returns to a pool where it still has native
files gets a new directory, `spaces/<space-id>/placement-<number>/files/`.
The number identifies the move. To find the new directory, open the owner's
page in Sync Admin and choose **Manage storage** for the space. Once the
worker opens the folder, **Native files** shows its path within the pool.
Point other applications at this directory. Sync leaves the old `files/`
directory alone. Revoke the old service account if retiring it.

For imported folders, Sync Admin shows the source name and keeps its
configured path private. If one server cannot find the selected source,
check that every server has the same storage settings. Other spaces stay
visible and a server that knows the source can still publish it.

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
or `space.adoptNative(plan)` only after approval. These calls wait for the
whole check. To show progress or let the user stop it, call
`space.import_review(command)` or `space.importReview(command)` with a start
command. Then read it without a command about once a second while its state
is `running`. Start it again if it was `interrupted`. The finished review
holds the plan, and `skipped` counts the items it leaves out. Use
`node.protected_filename()` and `node.read_protected_to()` in Rust to verify
and open a protected copy using a locally synchronized client. Write to a
temporary destination and publish it only after successful verification.

Once the first publication finishes, read `storage_status().server_sharing`.
It gives the operator's `limit`, the owner's signed `access` and whether
this device `can_manage` the grant. The grant is paused if access exceeds
the limit. After explicit confirmation use
`space.set_server_access(fsync_client::ServerAccess::Reader).await?`
or `await space.setServerAccess("reader")`. Use `Writer` / `"writer"` for
editing and `Off` / `"off"` to revoke. In Rust, `followed_spaces()` marks
verified memberships using this grant with `via_server`. Refresh navigation
on `Event::SpaceAccessChanged` even when the file tree has not changed.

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
  it stops new grants. `Devices::list()` and recovery list only the
  user's devices. To inspect the signer, call `Devices::list_with_services()`
  and check `DeviceInfo::is_enrollment_service()`. Removing a device
  invalidates its access, without erasing copies of readable data it
  already downloaded.
* Membership creation, invite completion and rotation must reject a
  plaintext enrollment key for an E2EE space before wrapping any keys.
  Both clients and servers enforce this rule. A device's existing approval
  and recovery flows for encrypted spaces are unchanged.

* A server grant is a signed keyring member of kind `server` with the
  reserved 32-byte zero member ID. Only the owner can add, change or
  remove it on an imported plaintext root. It can be a reader or writer.
  It includes history and cannot checkpoint or administer membership.
  Set `first_epoch`, `key_gen` and `chain_len` to zero, `inherited` and
  `checkpointer` to false and `link`, `expires` and `byte_limit` to null.
  A grant cannot be part of genesis. Upgrade clients and API replicas
  before opting in.
* `POST /v1/spaces/{space_id}/storage/import/review` starts, joins or stops
  the check of an offered source. The body is `{"action":"start"}`,
  `{"action":"restart"}` or `{"action":"cancel","id":"…"}`. `GET` returns its
  progress. Only the owner's primary device can call either. Neither accepts
  a path. `GET /import` still returns the plan itself for older clients. It
  answers `503` if the check takes longer than 45 seconds, and a retry joins
  the same check.
* Under `/v1/spaces/{space_id}/storage`, `POST /server-recipient` prepares
  a per-space recipient. The owner signs its key ID and role.
  `GET /server-recipient` retrieves the public key for rotation.
  Both calls return `space_id` and `public`. Check the space ID and the
  public key against the signed member before rewrapping keys.
* `GET /v1/spaces/{space_id}/storage/server-grant` returns the signed
  recipient's `key_id` and a `wrapped` seed sealed to the enrolled device.
  The KEM wrap uses purpose `0x0f` with the space ID, key ID, account ID
  and device ID in that order. Check the recovered recipient against the
  signed grant. The server checks the active grant and operator limit
  when authorizing access. Each writer signs edits with their own device.
  Clients check that device against its account chain and the role at
  the signed keyring position.
* A `spaces_changed` notification carries an empty reference. Refresh
  the visible space list over the authenticated API. Direct grants take
  priority. One server grant covers all eligible users without storing a
  separate membership record for each person.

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

CI checks the default storage matrix on each push to `main` and each pull
request. Run `scripts/test-storage-compat.sh` by hand before a release
from a full checkout. The compatibility check builds the actual client at `9edf80f`, exchanges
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
default managed store. The shared cases import a pre-existing folder or
prefix and demonstrate read-only access, two-way edits and revocation.

| Metadata | Local disk | RustFS 1.1.0 | NFS 4.2 | SMB 3.1.1 |
| --- | --- | --- | --- | --- |
| SQLite | 7 passed | 7 passed | 5 passed | 5 passed |
| PostgreSQL 19 | 7 passed | 7 passed | 5 passed | 5 passed |
| FoundationDB 7.4.8 | 7 passed | 7 passed | 5 passed | 5 passed |

The local and S3 runs used a temporary database and private RustFS prefixes.
The 30 mount cases ran the same Rust tests inside a KVM guest with Linux
6.18, a kernel NFS server, and Samba with an authenticated, sealed SMB
mount. The shared imports kept their private pool on a separate local disk.
SQLite metadata stayed on local disk. The mount tests exercise real
filesystem calls on loopback. WAN interruptions, physical NAS failover,
other S3 providers and petabyte-scale loads are untested by this matrix.

To repeat the full matrix, provide empty test directories on actual mounts,
the FoundationDB C client at build and runtime, and `fdbserver` and `fdbcli`
on PATH. Only run against disposable storage. The script uses a fresh
temporary directory inside each mount with support for mode `0700`,
a separate PostgreSQL database
for each case and a random prefix in a temporary FoundationDB instance.
Omit optional flags to mark their combinations as untested.
With NFS, the script also checks that an open file stays readable while
the filesystem library replaces or moves it. On SMB, the script uploads
a file, replaces it outside Sync and checks that **Save a copy** keeps
both edits. It also checks that moving the copy to Trash and restoring
it keeps the same version. It runs these checks with both history settings.
If the share ignores case, the script tests renames such as `photos`
to `Photos` in both directions and checks that the library keeps file
IDs stable.
These checks run before the matrix. They print their results in the
terminal and count toward the exit status. The CSV covers the matrix only.

```sh
python3 scripts/test-storage.py --foundationdb \
  --nfs /mnt/test-nfs --smb /mnt/test-smb --report /tmp/results.csv
```
