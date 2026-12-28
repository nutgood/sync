# Sync and Drive

**Sync** is a portable Rust client and self-hosted server for [Draft 0.3](PROTOCOL.md). It supports files and versions, collaborative documents, typed metadata, indexes, application event streams, blobs and end-to-end encrypted SQLite data.

[Try Sync in your browser](https://nutgood.github.io/sync/). Change a note on a laptop, see what the server saves and follow the keys a phone uses to read it. Both clients and the server run in the same tab. You can also [use the guide offline or host it yourself](docs/impl/playground.md).

**Drive** is the self-hosted sample app. The Svelte 5 interface calls the Rust client through a WebAssembly worker. Two browser profiles can edit the same data offline, reconnect and compare results. End-to-end encryption is the default. The [space storage guide](docs/space-storage.md) covers the optional server-readable profile and its compatibility checks.

**[Drive for iOS](iOS/README.md)** is a SwiftUI preview for iOS 27. Open shared folders, edit collaborative text, keep chosen files offline and seek through online video.

**[Drive for Mac](macOS/README.md)** is a native SwiftUI client for the same account. Browse files online, sync selected folders with Finder, work offline and review transfers from the menu bar. Requires macOS 27 or later.

[Start Drive](#start-the-demo) · [Build your own client](#build-your-own-client) · [Self-host with PostgreSQL 19](#start-with-docker-and-postgresql-19) · [Sync an existing SQLite app](docs/impl/sqlite.md) · [Run all 40 protocol calls](#run-the-rust-examples) · [Check storage costs](docs/impl/drive-storage.md)

**Use an existing NAS directory or S3 prefix.** [Share a mounted folder with everyone](docs/space-storage.md#share-a-mounted-folder-with-everyone) as read-only or read-write, including people who join later. You can also [review a private import](docs/space-storage.md#attach-an-existing-directory-or-s3-prefix) into a native, server-readable space. Drive can sync those files offline alongside a separate encrypted vault. The operator can read the imported names, contents, history and Trash. Existing [filesystem libraries](docs/filesystem.md) keep their original online-only interface.

Use test data. This proof of concept has not had a production security audit. A browser trusts the host that delivers its code.

![My drive with four folders, two photographs, a text file and a budget](docs/impl/drive/library.png)

## Start the demo

If you have a [bundled executable](drive/INSTALL.md#standalone-executable), run `./drive` from a private working directory. It includes the Svelte app, the WebAssembly client and the server. You can also [build Linux packages](drive/INSTALL.md#include-the-rust-clients) with both the native Sync app and the service client.

To start from source, install Bash, stable Rust via rustup, a native C/C++ toolchain, Clang with WebAssembly support, LLVM tools and Node.js 24 with npm. See the [prerequisites](drive/INSTALL.md#host-prerequisites-and-commands) for details. From the repository root, run

```sh
./drive.sh
```

The first source build downloads dependencies. **Open the private setup link printed in the terminal.** It expires in 24 hours and can be used once. Choose a username and a password of at least 12 characters. Save the recovery key outside Drive and confirm the two requested groups. Groups 1–16 appear on screen and in the saved file. The first group is the fixed key prefix. Keep both your password and your key.

Return to [http://127.0.0.1:8080](http://127.0.0.1:8080) to sign in. Ctrl-C stops the server. Run the same command to reopen the files in `drive-data/`.

### Start with Docker and PostgreSQL 19

Use the [Linux amd64 and arm64 container images](deploy/images/README.md), or build locally from the repository root and retrieve the private administrator key.

```sh
docker compose up --build -d --wait
docker compose exec -T drive cat /run/sync/admin/token
```

Open [Sync admin](http://127.0.0.1:8080/admin/), sign in with the key and create an invitation for the first account. The [Compose guide](deploy/compose/README.md) covers TLS, secrets, updates and paired database and file backups. Stop with `docker compose down` and keep the volumes.

For Kubernetes, [install the Helm chart](charts/sync/README.md). It provisions CloudNativePG with PostgreSQL 19 or connects to an existing database. The [homelab example](deploy/helm/homelab.yaml) separates Drive and Sync, keeps admin on a private hostname and uses Pocket ID and NFS. The [Gateway](deploy/helm/gateway.yaml) and [Ingress](deploy/helm/ingress.yaml) examples configure HTTPS routing. Use [offline maintenance](charts/sync/README.md#back-up-both-stores) for a matched metadata and file backup.

The native launcher uses SQLite by default. Existing installations can [migrate to PostgreSQL 19](docs/postgresql.md).

**Upgrading an existing server** requires a maintenance window for SQLite schema 2 and PostgreSQL schema 5. Stop all API processes and back up the database and corresponding files or objects together before starting the new version. SQLite upgrades on first open. Follow [the PostgreSQL upgrade procedure](docs/postgresql.md) for PostgreSQL. Old binaries cannot maintain the new indexes. To roll back, restore the matching backup before starting the old version.

**Update clients together.** Let pending edits finish and close old tabs. The first permanent deletion or newly published preview by an owner [upgrades that space to tree engine 2](docs/impl/drive.md#upgrading-an-encrypted-space). Older clients and service accounts need an update to continue syncing it.

- [Run multiple Sync API servers](docs/replicas.md) with shared S3 storage. Use the [PostgreSQL cluster profile](charts/sync/README.md#run-multiple-api-replicas) or [FoundationDB for a new distributed installation](docs/foundationdb.md).
- [Compare hosting options](docs/impl/benchmarks/README.md#hosting) in the offline report. Explore browser transfers, signed API requests, database recovery and storage estimates.
- [Measure small writes](docs/impl/small-writes.md) in Drive and the browser SDK. Compare API requests, database transactions and time to save.
- [Measure metadata and test throughput](docs/scale.md) with real uploads, retention and object deletion.
- [Monitor Sync with Prometheus](docs/monitoring.md) for transfer rates, interrupted responses, storage pressure and replica health.
- [Use PostgreSQL with an NFS export](docs/nfs.md) for an existing file server.
- [Run Drive separately from the Sync API](docs/browser-apps.md) and register additional browser clients.
- [Manage users and namespaces](docs/admin.md) in Sync admin. Sign in using [operator OIDC](docs/admin.md#operator-sign-in-with-openid-connect) or a private key. Inspect storage and access, adjust quotas and revoke sessions.
- [Connect an OpenID provider](docs/oidc.md) for browser sign-in and trusted native clients. New users need an invitation by default.
- [Pair the Rust CLI with Drive](docs/oidc.md#pair-a-rust-client-with-drive) to try a second app with its own encryption key and storage totals.

## Try it end to end

1. **Create and edit.** Choose **Add sample files** on the empty drive. Open **Field notes.txt**, choose **Edit**, save a new version and wait for **Synced**. Use the file menu to open **Version history** and restore an earlier draft. Try **Trip budget.csv** in table and text views.
2. **Share one file.** Open the menu on **First light.jpg** and choose **Share → Create view-only link**. Paste the entire link into a private window. The photo opens without an account. Download it there, then use **Revoke link → Confirm removal** in the owner window. Refresh access with **Sync now** in the viewer.
3. **Pair another browser.** Sign in to the same account in a separate browser profile. Choose **Pair with another device**. In the original profile, open **Devices**, compare both values and approve the request. Edit a file in one profile and watch it update in the other. Use **Sync details → Create checkpoint** to sign a snapshot of the current space.
4. **Give a second account edit access.** Use `./drive.sh invite`, run `./drive invite` beside the standalone executable or create another invitation in Sync admin. Register a different user in another profile. In the owner's **Share** dialog, enter their local username or verified provider email, select **Can edit** and create an invitation. In the recipient's **Shared → Open invitation**, paste the private invitation, check it and accept. The owner must refresh access, review the request, compare the account ID with the recipient and grant access. Both accounts can now edit the shared item. Change the recipient to **Can view** or remove them to end write access.
5. **Work offline.** Use **Make available offline** on a folder. Check **Offline files**, disconnect, open the downloaded files and add a note. Reconnect and watch it arrive in the second browser. Use [File views](docs/impl/views.md) to publish an encrypted index and verify it on the other device.
6. **Write together.** Open a new collaborative document in both profiles. Format some text, name a version and edit on each device. [Documents](docs/impl/documents.md) describes merging, restore and plain-text exports.
7. **Try the other APIs.** Connect a [service account](docs/impl/machines.md#connect-an-automation-client) for automation or try temporary folder access. Use [Developer tools](docs/impl/developer-tools.md) to inspect the signed log, merge edits to a shared mosaic and fetch a blob by its manifest ID.
8. **Edit Office files.** Choose **New Office file** to start a document, spreadsheet or presentation. On narrow screens, open the arrow beside **Upload**. You can also open a DOCX, XLSX or PPTX, change text or values and save it as a new encrypted version. Use **Edit a copy** to import older Word, Excel or PowerPoint files without changing the original. See [Office in Drive](docs/impl/office.md) for full layouts, local recovery and PDF export.
9. **Play or read part of a file.** Open a video your browser supports and seek to a later scene. Try the same in a fresh view-only link. With service workers enabled, Drive requests the ranges it needs as you play. For a large PDF, jump to a page or search for text. In a ZIP, use **Search archive** to find and download one entry.
10. **Empty Trash.** Move a test folder to Trash. Review the item count, cancel, and check that the folder is still there. Only confirm permanent removal on disposable data. See [what gets removed](docs/impl/drive.md#empty-trash) for shared items, old clients and retention.

See the [two-browser guide](docs/impl/drive.md) for detailed steps, including what recipients can see after an access change.

<p>
  <img src="docs/impl/drive/mobile.png" width="29%" alt="Mobile file browser">
  <img src="docs/impl/drive/database-mobile.png" width="29%" alt="The trip planner with six votes and a packing list on a phone">
  <img src="docs/impl/drive/shared-mobile.png" width="29%" alt="A photo opened through a view-only link on a phone">
</p>

## Build your own client

Use the [Sync transfer guide](docs/impl/transfers.md) for browser and Rust applications.
Save files with `space.put`, submit selections together and stream verified reads to a destination.
The same client handles application blobs, offline edits and SQLite changes.

Run `python3 scripts/package-sdk.py` to build an installable `@fsync/browser`
package and a static-site ZIP in `dist/sdk/`. Both include the worker scripts,
WebAssembly, TypeScript declarations and dependency notices. For development,
`./drive.sh build-sdk` produces the module in `crates/fsync-web/dist/`.
The [file example](crates/fsync-web/example/files.ts) and
[SQLite example](crates/fsync-web/example/library.ts) import only the public module.
The [native example](crates/fsync-e2e/examples/transfers.rs) creates two temporary
devices and checks every byte.

Run `./drive.sh bench-sdk` for a paired test and an offline graph on your
machine. The [recorded client benchmarks](docs/impl/benchmarks/README.md#sync-clients)
compare the standalone SDK with Drive and show native transfers, browser
exports and SQLite attachments.

## Try SQLite sync

Open **App data → Try trip planner**. Have each browser edit the same stop while disconnected. Add votes, change tags and edit the note. On reconnect, check the combined result in both the planner and the SQL console. **Try a merge → Run merge** also demonstrates a conflict using two local copies on a single device.

![Competing changes to the same SQLite row and the merged result](docs/impl/drive/database-merge.png)

**New database** accepts application-defined schemas. **Import SQLite** reads a standalone snapshot. Use a stable primary key, including composite keys, and choose how each column merges. Counters add, sets merge membership, collaborative text merges edits, and ordinary values retain competing versions for review. Review hidden rows, resolve duplicate inserts or key moves, and compare a historical snapshot with what its author saw. Test a schema migration on a copy before applying it.

To start with an existing file, [download the sample music database](drive/tests/data/Music.sqlite) and [follow the two-browser exercise](docs/impl/sqlite-example.md#continue-in-drive). Two offline updates turn 13 plays into 18, and you can verify the export with the SQLite command line.

The [SQLite integration guide](docs/impl/sqlite.md) covers supported SQL, triggers, limits, migrations, history and permissions. Direct writes through a separate SQLite connection stay outside Sync. Use the SDK for every replicated write. **Upload** treats a database as a regular file. **Export SQLite** creates a plaintext copy.

## Run the Rust examples

Each example starts a temporary loopback server with its own test accounts and checks the result. No Drive account or persistent server is required.

```sh
cargo run --locked --release -p fsync-e2e --example sqlite
cargo run --locked --release -p fsync-e2e --example albums
cargo run --locked --release -p fsync-e2e --example application
cargo run --locked --release -p fsync-e2e --example documents
cargo run --locked --release -p fsync-e2e --example protocol -- --routes
cargo run --locked --release -p fsync-e2e --example sqlite_bench
```

| Example | What to look for |
| --- | --- |
| [SQLite music library](docs/impl/sqlite-example.md) | Disconnect two clients, restart one, reconcile a song and load the result on a new tablet after pruning the log. |
| [One photo in two albums](docs/impl/references.md) | Follow three readers through an offline title edit, an album-specific caption, membership changes, deletion and owner-only restore. |
| [Application](crates/fsync-e2e/examples/application.rs) | Define [typed metadata](docs/impl/typed-metadata.md), subscribe to an index, register a reducer, read by cursor and retrieve a blob. |
| [Documents](crates/fsync-e2e/examples/documents.rs) | Edit a document, tag a version and restore it with a new change. |
| [Protocol](docs/impl/api-coverage.md) | Count successful responses for all 39 HTTP routes and a WebSocket welcome. The guide maps every route and the separate section 13 client API to source and tests. |
| [SQLite benchmark](docs/impl/sqlite-example.md#measure-a-single-edit) | Compare local seed, edit and replay times with encrypted upload sizes and plaintext export sizes. |

## Before using your own files

- **Trust the host that serves the app.** It supplies the JavaScript and WebAssembly that handle your keys. Use HTTPS outside loopback. The server knows account and device information, access relationships, traffic timing and ciphertext sizes. Search and previews run in the browser.
- **Keep the entire share link private.** Its fragment contains key material. A link grants access to future updates and can cover retained history and trashed items within that share. Moving a share to Trash does not revoke access. Revocation cannot recall copies or keys already obtained.
- **Watch sync status before leaving.** An unlocked browser can stage changes during an outage. Pending writes live in that browser profile until uploaded. Use **Sync details** to export a stalled file before clearing site data. A fresh sign-in needs the server. [Drive tabs](docs/impl/drive.md#using-multiple-tabs) on the same browser profile share one device on supported browsers. Keep a tab open until sync finishes.
- **Keep separate backups.** Checkpoints help a new device reconstruct the tree after log truncation. They do not back up lost server data. Device approval or the recovery key unlocks a new browser after password sign-in. There is no email password reset.

Keep the same browser address when upgrading. Read [moving to a different origin](drive/INSTALL.md#moving-to-a-different-origin) before changing host, port or scheme. See [Drive design and limits](docs/impl/drive.md) for storage, sharing and compatibility details.

## Verify the implementation

See the [verification guide](docs/impl/drive-verification.md) for reproducible checks and [record a walkthrough](drive/demo/README.md) with disposable accounts.

| Command | What it checks |
| --- | --- |
| `./drive.sh bundle` | Builds a standalone executable under `target/drive-bundle/` for the build machine's platform. |
| `./drive.sh test` | Builds the standalone executable, runs native and WebAssembly tests, then exercises fresh instances in Chromium. |
| `./drive.sh test-wasm` | Runs portable Rust tests under Node.js without a browser. |
| `./drive.sh test-playground` | Builds the [interactive guide](docs/impl/playground.md) and tests the lessons, database replay, API tours and both packages in Chromium. |
| `./drive.sh test-writes` | Checks the [small write budgets](docs/impl/small-writes.md) on a temporary PostgreSQL instance. |
| `./drive.sh test-sdk` | Builds and tests a separate browser app against Sync, including an offline restart and interrupted transfers. |
| `DRIVE_BROWSER=firefox ./drive.sh test` | Runs the same browser scenarios in Firefox. Use `webkit` for WebKit. |
| `./drive.sh test-compose` | Checks container replacement, HTTP and HTTPS, PostgreSQL 19, operator key rotation and backup recovery. |
| `DRIVE_TEST_KIND_CONTEXT=kind-my-cluster ./drive.sh test-helm` | Verifies database failover and a full restore in a [disposable kind cluster](charts/sync/README.md#reproduce-the-checks). |
| `./drive.sh proof` | Advances a test clock, truncates logs, recovers a cold device and replaces a released checkpoint on a returning device. |
| `./drive.sh proof-web` | Removes the original log on a disposable host and verifies recovery, a 1 MiB download and a later write through a new browser profile. |
| `cargo test --workspace --locked` | Runs the native workspace tests, including protocol, persistence and multi-device flows. |
| `(cd drive && npm ci && npm run report:hosting)` | Creates `dist/sync-hosting.html` at the repository root. Open it locally to compare the recorded measurements. |
| `python3 scripts/benchmark-drive.py --volume drive-test-nfs --out check` | [Compare two releases](docs/impl/drive-transfers.md#compare-split-releases-on-postgresql-and-nfs) with separate Drive and Sync origins, PostgreSQL 19 and a disposable Docker NFS volume. Add `--full` for 150 transfers. |
| `./drive.sh storage --shape drive --nodes 1e6 --verify` | Builds a million-node tree, seals every page and checks the recovered bytes. |
| `./drive.sh storage --shape drive --nodes 1e6 --verify --changes 10,100,1000` | Measures extra encrypted pages for a second checkpoint. Temporarily stores the original tree and index. |

A one-billion-node synthetic Drive tree used **282.66 GiB** of compact encrypted checkpoint pages, down from **336.72 GiB**. That includes directory entries, folders and retained deleted nodes. Keeping the original checkpoint and a second one after 1,000 mixed operations added **32.81 MiB** of encrypted pages. File contents, manifests and additional history are separate. The [storage report](docs/impl/drive-storage.md) explains the cost per node and includes reproducible commands and raw measurements.

## Source map

- [Portable Rust architecture](docs/impl/architecture.md), [target checks](docs/impl/portability.md), [protocol decisions](docs/impl/decisions/) and [open specification questions](docs/impl/spec-issues.md)
- [Sync client](crates/fsync-client/), [browser adapter](crates/fsync-web/), [native adapter](crates/fsync-client-native/) and [Svelte application](drive/src/)
- [Playground in Rust](crates/fsync-playground/), [Svelte guide and inspectors](drive/playground/src/) and [browser tests for the guide](drive/playground/tests/)
- [SQLite SDK](crates/fsync-sqlite/), [document engine](crates/fsync-document/), [application streams and blobs](docs/impl/streams.md) and [live presence](docs/impl/live.md)
- [Drive host and local identities](crates/drive/), [Sync server](crates/fsync-server/) and [end-to-end tests](crates/fsync-e2e/)
- [Original tree benchmarks](docs/impl/benchmarks.md), [browser tests](drive/tests/) and [sample artwork and prompts](drive/src/art/README.md)

## License

The [Source First License](LICENSE.md) applies to this project. Third-party dependencies retain their own terms.
