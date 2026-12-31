# Filesystem libraries in Drive

This guide covers the original `/v1/filesystem` interface. For a new
setup, use a [native space](space-storage.md#attach-an-existing-directory-or-s3-prefix)
to sync ordinary files or S3 keys with offline devices, version history
and sharing. If migrating an existing library, complete the
[migration checks](#check-a-library-before-migration) before attaching the source to a space.

A **filesystem library** is a directory that Sync serves as ordinary files. Point Drive, an SMB share and a photo indexer at the same directory. A photo written by a camera importer appears in Drive after a scan. An edit saved from Drive appears on disk under its usual filename.

**The host can read the names, file contents, upload staging, Trash, index and history.** Drive labels the library **Unencrypted on server**. Access still requires an authenticated device and an account grant. Use HTTPS. Other applications with filesystem access have their own access controls and can bypass every Drive rule.

Choose the boundary per space.

| Need | Use |
| --- | --- |
| Keep the operator out of the contents | Ordinary encrypted Sync spaces, the default |
| Give a specific application access to encrypted data | Grant a [service account](impl/machines.md) access and run an authorized client |
| Sync an existing folder with other applications and offline devices | [Review a native plaintext import](space-storage.md#attach-an-existing-directory-or-s3-prefix) |
| Keep serving an online-only filesystem library | Keep its mapping as described below |

Attaching a library leaves encrypted spaces alone. Clients explicitly choose a library to upload to. Libraries are online, use revision checks and have independent history. They have no encrypted replica, public links, per-folder grants or offline CRDT merge. An external writer can disregard a conflict, so give write access only to trusted applications.

## Attach the first library

Use **one active Linux API process**. The API can serve separate Drive web containers. Cluster mode refuses this configuration. The library uses a local SQLite index even if Sync stores accounts in PostgreSQL. Make an independent backup before sharing a real directory.

Use a host kernel and container runtime that support [`openat2`](https://man7.org/linux/man-pages/man2/openat2.2.html) and [`statx` mount IDs](https://man7.org/linux/man-pages/man2/statx.2.html). Linux introduced these in 5.6 and 5.8 respectively. Sync uses them to open paths inside the library and check that the root and private state share a mount. Check the host kernel even if the container has a recent Linux distribution.

1. Start Sync, create the intended account and sign in. Copy its 64-hex-digit account ID from **Devices** in Drive or **Users** in Sync admin. A display name or OIDC email can change.
2. Pick an existing directory such as `/mnt/nas/photos`. Reserve an empty **private sibling** such as `/mnt/nas/.sync-photos` for the same mount. Only export `photos` to other applications. On the host, create or grant the API access to a separate persistent **local** index directory. The API must be able to create and lock files and sync directory changes. Its container runs as UID and GID 10001.
3. Copy [the sample mapping](../deploy/filesystem.example.toml) to a private configuration file. Set `owner` and the paths as seen **by the API**. For a NAS mounted over NFS set `require_nfs = true`. Use a dedicated parent mount containing only the intended library and its state. Keep credentials, the server data directory and the index outside it.
4. Start or recreate the API with the mapping. Reload Drive and open **Photos**. Verify a test edit from both applications. Check **Version history**, then move the test file to Trash and restore it. Check that an unrelated account cannot see the library.

The following mapping fits the Compose and Helm examples. Replace the placeholder before starting. Multiple `[[space]]` tables share one index directory. Give each a unique ID and separate paths.

```toml
index_directory = "/var/lib/sync-index/catalog"

[[space]]
id = "photos"
name = "Photos"
owner = "REPLACE_WITH_THE_64_CHARACTER_ACCOUNT_ID"
root = "/libraries/photos"
state = "/libraries/.sync-photos"
history = "managed"
keep = 5
scan_seconds = 60
```

For a binary installation, use absolute host paths in the file and set `FSYNC_FILESYSTEM_SPACES_FILE=/etc/sync/spaces.toml`. Paths must be real directories without symlinks. Sync can create the final private state and index directories with mode `0700` if the parent exists. It never creates the public root. Invalid configuration prevents startup. A missing or mismatched volume makes only its library unavailable.

### Docker Compose

In the existing project's private `.env` set the three paths below. Create the configuration file and both host directories first. The config must be readable by the API user. Choose a local filesystem with SQLite locking for the index. Set directory ownership on the host or NAS before starting, without recursively changing existing files.

```dotenv
SYNC_LIBRARY_CONFIG=/etc/sync/spaces.toml
SYNC_LIBRARY_ROOT=/mnt/nas
SYNC_LIBRARY_INDEX=/var/lib/sync-index
```

Add the overlay to the **same** Compose project, retaining your existing profiles. For a [split installation](../deploy/compose/README.md) use

```sh
docker compose -f compose.yaml -f deploy/compose/split.yaml \
  -f deploy/compose/filesystem.yaml up -d --wait
```

For the bundled app omit the split overlay. The mounts go only to the `drive` service, which runs the Sync API. Mount a remote export on the host before bringing the project up. After remounting, recreate the API container if the old bind still points at a stale mount. Avoid exporting a parent directory that also contains unrelated data.

### Kubernetes

Supply two existing PVCs and a Secret with key `spaces.toml`. The root claim is mounted at `/libraries` and the local index claim at `/var/lib/sync-index`. Use a persistent block volume formatted for Linux with a single writer for the index. Mount the root and state through one claim. Separate binds can have different mount IDs even on the same underlying volume.

```yaml
filesystem:
  enabled: true
  existingSecret: sync-libraries
  rootClaim: sync-library-files
  indexClaim: sync-library-index
```

Check [volume ownership behavior](https://kubernetes.io/docs/tasks/configure-pod-container/security-context/#configure-volume-permission-and-ownership-change-policy-for-pods) before mounting any existing collection. The chart uses group 10001 and `OnRootMismatch`. A kubelet or CSI driver can recursively modify permissions, including those on private history. Use a driver configured to preserve existing permissions, or validate root ownership and permissions on a disposable copy. Verify mode `0700` on each private directory after a remount. Keep API replicas at one and restart the API after changing a Secret.

## Accounts and permissions

Add `editors = ["…"]` and `readers = ["…"]` under the relevant `[[space]]`, using account IDs. An account may appear once per library. Restart the API to apply changes. In **Sync admin → Users**, open an account to confirm its grants. Library grants apply to the entire tree, including history and Trash.

| Role | Read current and retained data | Write, move, delete and restore | See usage and permanently purge |
| --- | --- | --- | --- |
| Reader | Yes | | |
| Editor | Yes | Yes | |
| Owner | Yes | Yes | Yes |

The file owner, group and ACL on disk control what the API itself may do. Use a dedicated service UID and a shared group for cooperating writers. For new files and folders, `gid`, `file_mode = 0o660` and `dir_mode = 0o770` set a group and modes explicitly. Defaults follow the parent directory's group access. The service account must be allowed to set the requested group. Test inherited ACLs on the intended filesystem.

When replacing a file Sync tries to retain its UID, GID, permissions and supported ACLs. It can refuse an edit or deletion when it cannot preserve or restore these attributes. With `preserve_owner = false` a replacement or restored copy may belong to the API UID. This changes how applications can access the file. Use it only for a shared library where that is acceptable. Unsupported metadata, platform-specific extended attributes or a NAS-specific security descriptor may need a separate migration plan.

## Scans, history and budgets

- Opening a folder refreshes that folder. Background scans walk the tree and wait `scan_seconds` between passes (5–86400, default 60). Discovery can take longer on a large tree. An ambiguous metadata change on a large file leaves the last indexed row visible while Sync compares its bytes in the background. Refresh after a scan. A busy file can temporarily reject reads or edits. Moving a folder to Trash finishes these comparisons first, without blocking other requests.
- History stays with the name when an application saves over a file and keeps the previous one as a backup, such as `drawing.bak`. The backup becomes a separate item. This also applies if several files exchange or shift their names between two scans.
- A file or folder keeps its item and history if you move it and leave a symlink under the old name. If a file with several hard links or a nested mount takes the old name instead, the history stays hidden with that name until it is an ordinary file again.
- A second Linux NFS client may still read the previous contents after Drive restores a file from Trash. Linux can cache which file a name points to. Changing `scan_seconds` in Sync cannot clear another client’s cache. If this delay matters, test `acdirmin=1,acdirmax=1` on the reader’s mount and measure the extra requests. The `lookupcache=none` option asks the server to check names and can cost much more on busy shares. Neither option changes an already open file handle. See [how Linux caches NFS directory entries](https://man7.org/linux/man-pages/man5/nfs.5.html).
- On Linux SMB mounts, keep `serverino` enabled. If the share ignores case, use `serverino,nocase`. Otherwise a second spelling of a folder can make Linux discard the server’s file IDs across the mount. Sync checks ASCII case changes against its catalog before looking up proposed names. This check cannot cover folders that Sync ignores or has yet to scan, case changes outside ASCII, or lookups by other programs. Test your filenames on the actual share.
- On storage that ignores case, a new spelling of a name keeps the item and its history, even if an application also saves over the file before the next scan. From Drive, Sync renames it through a temporary `renaming-…` name in the same folder. An interruption can leave that name in place, and you can rename the file again.
- `history = "managed"` is the default. It avoids copying a whole collection on attach. Sync protects the previous contents of a file it replaces and moves Drive deletions into private Trash. An external deletion or overwrite may leave no recoverable bytes.
- `history = "full"` snapshots each observed file version, including files already on disk. Plan for a second copy of the collection plus history. If the scanner has yet to reach a file up to 1 MiB, a complete read tries to save that version before returning. Partial reads and larger files stay on the normal scan schedule. Reads still work if history storage is full or the copy workers are busy. A file modified twice between scans may have only its last state captured. Check the owner's storage view for uncaptured items before relying on any version. Moving a file or folder to Trash needs no history space. Trash keeps the original, and Sync makes no extra copy of files it has yet to snapshot. Neither mode replaces backups.
- `keep` limits retained versions per file (1–100, default 5). Optional `max_history_bytes` bounds the space for snapshots. Sync can refuse a replacement if it cannot protect the incumbent. Free space or increase the budget before retrying. Restoring a retained version or an externally deleted file needs free disk space but no history budget, unless the current contents still need a snapshot. The restored file gets its own snapshot once there is room. When a scan runs out of space it logs one warning with the number of files left without a snapshot, and tries again on the next scan.
- Trash is separate per library. **Empty trash** requires an owner and the revision of the listing they reviewed. Sync refuses it if anything was deleted since. Changes to other files do not interfere. Optional `trash_days` automatically purges eligible deletions after 1–36500 days. Omit it to keep Trash until an owner empties it. Reclamation runs in the background, in short steps that leave the library available.
- Upload reservations default to 256 GiB in total (`max_staged_bytes`). `max_user_staged_bytes` can set a smaller per-account limit. At most 256 unfinished uploads per library and 64 per account can be active. Unfinished transfers expire after one day without a successful part. `min_free_bytes` defaults to 64 MiB. Leave space for the staged upload, a private copy, retained versions, Trash and external writes. Apply any overall limit at the filesystem as well.
- An optional `ignore` list **replaces** the defaults. Each pattern matches a single case-sensitive name, with at most one `*`. Defaults are `.nfs*`, `.snapshot`, `.snapshots`, `#recycle`, `@eaDir`, `~$*`, `.~lock.*#` and `.DS_Store`. Sync skips symlinks, hard-linked regular files, special files, nested mounts and unsupported names. A folder containing skipped entries cannot be moved to Trash. Resolve those entries from the host first.

## Conflicts and recovery

If the library appears in Drive but never lists its files, look for `filesystem library offline` in the API log. Check that the API user can reach the intended mount and write to the private directory and index. If the log says `Function not implemented`, check system call support in the kernel and any emulator. In an ARM64 test, QEMU user mode 7.2.22 could start the API but could not open a library. QEMU 10.0.13 passed the same test with the same binaries. Keep the existing index and private state while diagnosing an unavailable mount.

Drive sends the revision it edited. If an external edit wins, use **Save a copy** to publish the staged bytes under another name. Check live files and Trash after an interrupted move. Recovery prefers to preserve both files over replacing a newer public name. Allow the scanner time to finish. On NFS, a replacement can briefly leave the public name absent. A crash during a portable directory move can leave an empty reservation. Inspect both paths and private recovery state before removing an empty directory and retrying.

For cooperative external writers, close files promptly and use a temporary file followed by a rename. Sync watches displaced files for changes over a one-minute quiet period and can recover late edits into Trash. A writer retaining an open descriptor past that period, or using a writable memory mapping, can still lose changes. No scanner can recover bytes it never observed.

Back up the **public root, private state (including `space.id`) and local index together**, alongside the matching account database and deployment configuration. Stop external writers and the API first. Take a filesystem snapshot that preserves inode identities, timestamps, owners, ACLs and hidden files. Keep the SQLite directory intact, including any WAL. Restore the set offline and verify it on an isolated host before reopening access. Protect the backup as plaintext.

The index binds the library ID, owner, exported root identity and private marker. A changed root inode, missing marker or change in reported birth time can make a restored library unavailable. Use compatible kernels and mount options on failover hosts. Never delete or hand-edit the marker to force adoption. A file-by-file copy to a new filesystem can be attached as a **new** library with a fresh ID, state and index. This imports the live files only. Preserve the old set separately for history and recovery.

## Check a library before migration

In Drive open the library, then **Library storage → Check migration**.
Only the owner can run this read-only check. It compares the mounted tree
with the current catalog and reports totals. It does not reconcile files,
expire uploads, replay intents or disclose host paths and other account IDs.
Normal background work continues. If the index changes, wait for a full
scan to settle and check again.

Keep serving the original library whenever the check reports a blocker.

* An ordinary directory cannot transfer read and write grants, previous
  versions or Trash into a new space. Preserve the old library and its
  configuration, local index and private state together. Avoid clearing
  history or deleting Trash just to get a clean report.
* Complete uploads and recovery work first. Review ignored directories
  and unsupported files separately. Attaching the same root could expose
  entries that the old library deliberately excluded.
* A clean report covers the live files at the time of the scan. It neither
  detaches the export nor authorizes a new space.

For a clean cutover, pause writers, take a paired backup, repeat the check,
stop serving the legacy mapping and follow the [reviewed import procedure](space-storage.md#attach-an-existing-directory-or-s3-prefix).
Do not start both paths against the same directory. Validate the destination
and an outside reader before resuming writes. To retain an existing library
with blockers, keep it connected and import an independent, reviewed copy of
selected current files into a different root.

Clients can send the non-mutating `reviewMigration` action via
`sync.filesystem(id)?.action(Action::ReviewMigration).await?`. The `migration`
reply contains `blocked` and a `review` with counts of files, folders,
bytes, readers, editors, earlier versions, Trash, uploads, pending work,
ignored entries and unsupported entries, plus a `changed` flag. A large library
takes longer than one request. While `running` is true the counts are
incomplete and `blocked` stays true. Repeat the same action to wait for the
result. The server abandons a check that nobody asks about for a minute. A
failed or interrupted check cannot establish readiness.

## Client integration

Discover grants with `Sync::filesystem_spaces()` and open a library with `Sync::filesystem(id)`. See the [Rust client](../crates/fsync-client/src/filesystem.rs) and [typed actions and responses](../crates/fsync-proto/src/filesystem.rs). The HTTP routes use the same signed session as the rest of the API.

| Method and path | Purpose |
| --- | --- |
| `GET /v1/filesystem` | List the caller's libraries |
| `POST /v1/filesystem/{id}` | List, changes, versions, conditional updates, upload reservations and retention |
| `POST /v1/filesystem/{id}/read` | Read a version or range up to 4 MiB |
| `PUT /v1/filesystem/{id}/uploads/{upload}/{offset}` | Append a serial part up to 4 MiB |
| `PUT /v1/filesystem/{id}/uploads/{upload}/{start}/{attempt}/{offset}` | Send parts of one upload attempt concurrently, up to 4 MiB each |

Use `read_to` with a pinned revision and an ordered byte sink for a download. The range is half-open. Discard partial output if the revision changes, permission is lost or the transfer is canceled. Drive streams large downloads to the browser's save picker where available and commits the destination only after the complete byte count arrives.

For uploads, reserve the file with `Begin`, stream it with `write_from` and publish with `Finish`. Use `write_attempt` for progress and retries across calls. The SDK adapts to each direction's measured speed, keeps up to four ranges in flight and retries transient failures per part. Leave request buffering off in front of the API. Slow or stalled bodies are subject to Sync's upload timeouts. Install the matching API before upgrading Drive or the SDK.

When implementing the HTTP client directly, follow these rules.

1. Read `UploadStatus` on the original device before resuming. A listing may already be stale. Use its returned offset as `through`. If positive, call `UploadChecksums` starting at `offset=0`. Compare SHA-256 digests of each consecutive 4 MiB block and the final partial block against the selected file. Each reply contains **at most 16 digests**. Advance `offset` by the verified bytes and repeat from the next 4 MiB boundary with the same `through` until every saved byte matches. Stop on a mismatch. If the server position changes, obtain a fresh status and verify again.
2. Set `start` to that verified position and generate a fresh random 16-byte `attempt` in hex. Keep both fixed when retrying parts of the same source. `offset` is an absolute file position. A different device cannot use the upload handle.
3. Keep at most four parts outstanding. The server waits for missing earlier bytes and only acknowledges a contiguous, flushed prefix. Already queued adjacent parts from the same session and upload attempt may share a single file flush and catalog commit. The server limits extra parts using recent storage speed and the library’s free-space reserve. A part’s acknowledgment covers at least its own end. Responses can arrive out of order. Track the contiguous confirmed prefix, and check `UploadStatus` after an interruption. The server compares overlapping bytes on retries, even if a part changed size. A new attempt can take over only at the current offset. A competing attempt must recheck the prefix.
4. Use a stable idempotency key when retrying a mutation whose response was lost. A dropped `Finish` reply can follow a successful save. Recover the receipt before reporting the result. Use a new name on `Finish` to keep a conflicting upload.

A listing longer than one page can change between requests. Compare `scope` on each page. It advances only if that folder, or Trash, changed. `revision` covers the whole library and is the cursor for `Changes` and `EmptyTrash`. Keep the one from the **first** page.

Some `invalid_request` problems have a longer `type` that names the reason.

| `type` ends in | Meaning |
| --- | --- |
| `:file_owner` | The API user may not preserve or restore the file's owner. See `preserve_owner` |
| `:file_permissions` | Permissions, ACLs or special mode bits cannot be preserved |
| `:host_permissions` | The host denied the API access to the file or folder |
| `:folder_in_itself` | The destination is the folder itself or a folder inside it |
| `:ignored_name` | The library's `ignore` list excludes the name |
| `:incomplete_snapshot` | An externally deleted folder has files without a retained copy, so Sync cannot rebuild it |
| `:too_deep` | The path has more than 256 nested folders |
| `:too_many_entries` | A folder has more than 250,000 entries |
| `:unsupported_entries` | The folder contains links, excluded names or other entries that Sync cannot manage |

Do not put these bytes in the encrypted-space outbox or rely on the host to keep the contents private.
