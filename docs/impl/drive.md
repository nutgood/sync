# Drive walkthrough and implementation notes

[Start Drive](../../drive/INSTALL.md) with the standalone executable, the
source launcher or Docker Compose. The same Svelte application runs in all
three. Drive uses the [portable Sync core](architecture.md) in the
`org.fsync.drive` namespace on one server. Try the steps below with sample
data. Use a host you trust to serve the code that handles your keys.

The examples below use the default encrypted profile. For a
[server-readable home](../space-storage.md#operator-defaults) or a native
NAS directory, the same browser and sync engine handle uploads, offline
work and conflicts. The server can read names, contents, application
records and history in a server-readable space. Check the destination
before copying from an encrypted vault.

## Upgrading an encrypted space

Update every Sync replica before serving the new Drive build. Update SDK
clients and service accounts before enabling new features. Close old
tabs after pending changes finish. The first permanent deletion or
publication of a new file preview by the owner enables tree engine 2 for
that space. The SDK also exposes `Space::enable_tree_v2()` to the owner.
This signed change is one-way. It preserves other engine requirements.
Version 1 clients cannot continue syncing the upgraded space. Update them
in place and keep their local storage until pending work is recovered.
Reading a file without publishing a preview leaves the policy alone.

When **Update Drive** appears, open **Sync details** or **Review update**.
Export any pending files you want to keep separately. Save your work,
close the other Drive tabs and select **Reload Drive** at the same address.
If the warning persists, the host may still serve an older build. Clients
released before this warning was added can still display **Synced** while
an upgraded space is paused. Reload those tabs even if they appear current.

If an old tab still has an upload in progress, keep its browser profile
and reload at the same address. Choose **Review changes** or open
**Sync details**. A draft whose destination was permanently removed
stays available for export while unrelated files sync. If the device
was away long enough for the original log entry to expire, Drive tries
to verify the change from the remaining history. When it cannot,
compare the local export with the current version before applying it
again. **Retry sync** leaves these recovery copies alone.

If you saved the same file several times offline, **Version history**
may show a conflict even on a single device. This can happen when
Drive cannot tell whether an intermediate save reached the server
before the log expired. Download the versions to compare them, then
choose **Keep** on the version you want. Choosing **Local copy** queues a
new upload. After you verify it on another device, you can discard the
original recovery copy in **Sync details**.

For a file whose preview predates the upgrade, Drive also checks the
previous encrypted preview stream. It requires the same file version and
verified author. If an old checkpoint lacks authorship information, use
the original. Sync cannot accept a new attachment once the source log row
has been truncated. Editing the original creates a new version.

## Try it in two browsers

1. **Create a file revision.** Register with the setup link and save the
   recovery key. Choose **Add sample files** on the empty drive. Open
   **Field notes.txt**, select **Edit**, save a change and wait for
   **Synced**. From the file menu, open **Version history** to inspect or
   restore a previous revision. Open **Trip budget.csv** to compare the
   table and text previews.
2. **Add a second device.** Use a different browser profile and open the
   same server address without the setup link. Sign in with the same
   username and password. Choose **Pair with another device**. On the first
   device, open **Devices**, compare the code and fingerprint on both
   screens and approve. Open the edited file on the new device. A second
   tab in the same profile shares the first device's storage and lock.
3. **Edit a document together.** Choose **New document** or open the arrow
   beside **Upload** and select **Collaborative document**. Give it a name.
   Type a few lines, select a phrase and choose **Bold**. Use **Fields and
   list** to add a meeting point and a packing list. Open **Document
   versions**, name the revision and choose **Save version**. Open the
   same document on the second device and type at different positions.
   Watch the [live cursors](live.md) and check that both edits appear.
   [Document editing](documents.md) also covers restoring a version and
   downloading plain text. **Writer copy** makes an independent Office
   file in **My drive** with the current text and formatting.
4. **Try a network outage.** Close the editor and choose **Make available
   offline** from the document's menu. Do the same for **Travel plans**.
   Check **Offline files** for a green check on each selection. Keep the
   unlocked tab open and disconnect just that browser. Open the document
   again, edit it and wait for **Saved locally**. Make a separate edit on
   the online device. Reconnect the first browser and check both edits.
   [Offline selections](offline.md) belong to one browser profile. Select
   nested shares separately.
5. **Check a file index.** From **My drive**, open **File views** and choose
   **File type** or **Size**. Select a group and choose **Publish
   index** on the first browser and **Verify index** in the same view on
   the second. A new upload makes the old index stale. **Update index**
   publishes fresh results. [File views](views.md) cover files in the
   current space and stop at shared subtrees.
6. **Sign a checkpoint.** In **Sync details**, make sure there are no
   pending changes. Choose **Create checkpoint** and compare the revision
   with the listed snapshot. A checkpoint helps a fresh device open that
   space after old log entries expire. Keep a separate
   [server backup](../../drive/INSTALL.md#backup-and-restore).

## App data and developer tools

These examples use the space shown in each dialog. A normal subfolder
shares its parent's space. For a separate audience, share a folder first,
then open the shared folder before creating any app data. A folder ZIP
only exports the files and documents in the tree.

- **App data → Try trip planner** opens a [SQLite database](sqlite.md).
  Vote for Lago di Braies, then choose **SQL → Run SQL** and find the new
  vote count. On the second device, choose **App data → Open trip
  planner** and check the vote. **Try a merge → Run merge** creates a
  fourth stop and edits it through two independent handles on the same
  device. Use **Review names** to resolve the competing names. **History**
  shows verified transactions. **Export SQLite** writes an unencrypted
  database to your device. Use **New database** or **Import SQLite** to
  try an application schema. [The native example](sqlite-example.md)
  demonstrates the same SDK with a music collection.
- **Keep database offline** in the toolbar or **Schema → Keep offline**
  selects the open database version and its schema catalogue. Close the
  dialog and check for **Available offline** under **Offline files →
  Databases**. Leave the signed-in tab open, disconnect and reopen the
  planner from there. Change a vote, reconnect and check it on the
  second device. [Database selections](sqlite.md#prepare-for-disconnection)
  are independent of folder selections. Save separately referenced files
  before disconnecting.
- **Account menu → Developer tools** opens the [lower-level SDK
  demos](developer-tools.md). In **Mosaic**, choose **Try sunset → Save
  mosaic** and open the canvas on the second device. Expand the signed
  batch under **Event log**. In **Blobs**, upload a small file. Compare
  the manifest ID and download it on the second device. This object lives
  outside the file tree. See [application streams and blobs](streams.md).
- **Service access** on a folder grants a [machine account](machines.md)
  access to that space. Use a new folder containing a couple of files.
  Choose **Can write**, allow checkpoint signing and select **Grant
  access**. Try **Inspect folder**, **Save report** and **Sign checkpoint**.
  Check the report's **Version history** for the service identity. Choose
  **Remove access** for that folder or revoke the service through
  **Account menu → Service accounts**. The demo service has separate keys
  in the same browser worker. Reloading or signing out drops its private
  keys. Grants survive until removed, revoked or expired. For an independent
  process, [connect the native service client](machines.md#connect-an-automation-client)
  and manage its folders from the same account menu.

## From a file selection to a second browser

1. [Svelte components](../../drive/src/Files.svelte) capture a folder and node ID when an action starts. The [worker bridge](../../drive/src/bridge.ts) passes a file as a Blob. No base64 copy of the file goes through the command JSON.
2. The [worker](../../drive/src/worker.ts) hosts [Rust via wasm-bindgen](../../crates/fsync-web/src/drive.rs). Rust reads slices, chunks and encrypts the file, builds its manifest and stages a local write. Drive shows the filename immediately. The file becomes available to open after the local write commits. On an idle connection the client can send encrypted chunks of a new file while it prepares the rest. An interrupted source never publishes a partial file.
3. The [Sync client](../../crates/fsync-client/src/) verifies the session and log, uploads encrypted objects and commits the write. The [Drive executable](../../crates/drive/src/main.rs) serves the app, the local identity service and the Sync HTTP and WebSocket endpoints on one origin. The [server](../../crates/fsync-server/) stores metadata in SQLite, [PostgreSQL](../postgresql.md) or [FoundationDB](../foundationdb.md). A default installation stores objects in local files. Operators can also assign [storage pools](../space-storage.md#named-storage-pools) per space.
4. Other enrolled devices receive updates and catch up to a verified log position. Each device verifies and opens the requested data locally. Directory traversal uses IDs, so same-name siblings and concurrent edits can be handled independently. A stale text edit can be saved as a copy.

Drive groups up to 24 consecutive files in the same folder when each is at most 256 KiB and the group totals at most 1,792 KiB. They share one signed change and can be exported individually while pending. A conflicting name triggers individual retries so the rest can still upload. A ZIP download can read up to six members in parallel while writing them in order.

[Transfer benchmarks](drive-transfers.md) measure first feedback, local preparation, peer visibility and cold downloads from 1 MB to 1 GB. The selection tests also time uploads and ZIP downloads for 24 files.

The `drive-web` Cargo profile enables whole-program optimization. It favors smaller code for the browser adapter and async client while leaving the chunker, compression and cryptography on the speed-oriented release settings. The launcher omits the WebAssembly debugging name section.

The production bundle includes fonts, icons, [sample artwork](../../drive/src/art/README.md) and the WASM client. The [standalone build](../../crates/drive/build.rs) embeds the release in the executable. The ordinary workspace build loads public files at startup. Both use the same [public file list](../../crates/drive-web/src/public.rs). Vite precompresses the final JavaScript, CSS and WASM with Brotli and gzip. The server negotiates these variants only for public files. The [asset test](../../drive/tests/assets.spec.ts) decompresses both responses and compares them with the uncompressed build. If an open tab requests an old worker or WASM file after an upgrade, the [reload flow](../../drive/tests/upgrade.spec.ts) preserves the invitation or link for the next load. A worker crash after startup locks the replica and offers to save an open text draft.

## Sign-in and recovery

The standalone host uses [local accounts](../../crates/drive/src/identity.rs) and one-use registration links. Usernames are case-insensitive, 3–40 ASCII characters, and start with a letter or digit. The remaining characters can also include underscores and hyphens. Invitation addresses ending in `@drive.invalid` identify accounts on this instance. Drive does not deliver email. [OpenID Connect](../oidc.md) can be enabled alongside local sign-in or used on its own. Provider accounts unlock automatically on an enrolled profile. An optional browser password can protect the local replica on shared computers. [First sign-in](../oidc.md#first-sign-in) covers upgrades and key storage.

For a local account, the [browser store](../../drive/src/store.ts) uses separate PBKDF2-SHA256 derivations for the login credential and the local device key. The login credential is password-equivalent for signing in and must travel over a trusted connection. The host uses Argon2id to verify it. The device key includes a random device salt and protects IndexedDB rows, tree pages and drafts with AES-GCM. Index keys that can contain names are encrypted as well. Other index identifiers, record counts and lengths remain observable.

Cached, pending and pinned E2EE objects already contain authenticated ciphertext. Drive stores these bytes directly in version 2 blob records. For server-readable spaces Drive wraps the file containers with the browser device key before committing them to IndexedDB. This protects local copies after sign-out. The Sync host can still read the files. It still verifies the requested chunks before returning file contents. A copy of the browser store can reveal which ciphertext is also present on the host. Keep the browser profile and the Drive origin trusted.

Drive commits groups of pending containers in strict IndexedDB transactions. Only durable groups can enter an early upload. A storage failure leaves the file unpublished. The download cache writes verified data and the corresponding size records in the same transaction. Drive can still save the file if that optional cache runs out of room.

Drive opens older, locally wrapped objects without a database rewrite.
A rollback build must support both local formats and the space's current
tree engine. The pre-upgrade build `9f555ee` can read both local formats
but only supports tree engine 1. A pending permanent deletion or preview
in one upgraded space can prevent the older build from opening the
entire local profile, including other spaces. Once a space uses
engine 2, roll forward or use a compatible engine 2 build. Keep the
browser profile and export unsent work before any rollback.

The worker keeps the short-lived login token in memory. A signed device challenge can renew an unlocked session during the host's 30-day device proof window. A fresh sign-in challenge prompts for a local account password or opens a provider sign-in window. Signing out stops the worker and leaves the encrypted local replica on that browser. Web Locks permit a single writer per account and browser profile.

### Using multiple tabs

Open the Drive address again in the same browser profile. A new tab joins the open account. Each tab has its own folder history, selection, dialogs and editor drafts. File changes, sync status and upload progress are shared. You can close the original tab after Drive has accepted an upload selection. Keep at least one tab open until the files finish syncing. A download to a local file still needs its destination tab.

Preparing a large upload doesn't hold up other work. You can open or reload tabs, save edits, rename files and download from any tab meanwhile. Upload selections are prepared one after another. Copying a file or saving it offline doesn't hold up edits either. Emptying Trash and sharing part of a drive wait for uploads and copies already in the queue. If an item in a drop can't be read, Drive uploads the rest and lists what it skipped.

Choose **Use another account** in the account menu to open a separate session. If several accounts are open, a new tab offers a choice. **Sign out** locks every tab for that account. An idle tab can rejoin when you sign in to that account again. A different account signing in leaves the tab locked. Other accounts and public links remain separate. Use separate profiles to simulate separate devices.

[Session discovery](../../drive/src/tabs.ts) uses short-lived Web Locks containing random session and tab IDs. Each account has one [shared worker](../../drive/src/worker.ts), one encrypted replica and one sync loop. Each tab has a private [message channel](../../drive/src/ports.ts) for commands and replies. The worker keeps the exclusive database lock across tab changes. It greets each connection before loading WASM. A connection made while a worker is closing can be lost, so a tab without a greeting connects again and sends nothing until one arrives. Browser profiles that disable shared workers or lock discovery use the dedicated single-tab path. A tab from an older release may need to reload before sharing is possible.

The [multi-tab tests](../../drive/tests/tabs.spec.ts) cover concurrent writes while the host is down, signing out with an unfinished draft, simultaneous reloads, loss of the original tab during encryption, isolated accounts and fallback lock ownership.

When a network blocks WebSocket upgrades, Drive switches to authenticated HTTP long polling. The shared queue still sends edits and receives changes automatically. **Sync details** shows **Reconnecting** for live updates. Sync retries the upgrade after 250–500 ms and increases the delay to 30–60 seconds if the gateway keeps blocking it. Successful HTTP polls do not reset that delay. Cursors resume when the live connection returns. The [proxy test](../../drive/tests/transfers.spec.ts) transfers and verifies a file while upgrades are blocked, then checks that both devices reconnect automatically.

### Tabs left open during an update

Each release names its scripts, styles and workers by their contents, and the
host serves only the current ones. A tab from the previous release keeps
working with the parts it has already loaded. When it first needs another
part, such as a reader or the Office editor, the host returns 404.

[Drive then requests its own page again](../../drive/src/release.ts). If that
page starts a different script, the tab shows **Drive was updated** with a
**Reload Drive** button. Any other failure counts as a connection problem.
Drive asks you to try again, and that works without a reload once the host
can be reached. This also covers a rollout where one replica lacks a file.

Drive never reloads by itself. **Reload Drive** first checks for open edits,
running transfers and unsynced changes. If it finds any, the tab stays open
and offers **Reload anyway**. Save and close your editors first, since the
banner is behind them.

If a page loads while its app is missing, Drive and Admin show a button to
reload. Shared links, invitations and sign-in responses stay in the address
until then. If the first script is missing too, the page shows **Still
loading** after 10 seconds. The [update tests](../../drive/tests/outdated.spec.ts)
replace a whole release under open tabs. Admin loads all of its code at once,
so an open console cannot lose a part later.

### Refreshing a tab

During a Drive update, a refreshed tab may show **Finish updating Drive**.
Save any editor drafts in the other tabs for this account, then reload or
close those tabs. Drive reopens automatically when the old version lets go
of the browser database. You have 90 seconds from the first reload. Refreshing
the waiting tab keeps that deadline. If you run out of time, sign in again
in the same profile. Leave the site's storage intact so pending changes
remain available. Other accounts can stay open.

When another tab remains open, the replacement page can rejoin the active worker. For a full restart, the worker prepares an [encrypted handoff](../../drive/src/reload.ts) for that tab. It contains the existing device unlock material and short-lived login context. This never includes the password, recovery key or an operator key. Admin uses its own handoff scoped to the current operator session.

A non-extractable one-use Web Crypto key is stored in IndexedDB. The sealed payload stays in memory until the page is hidden for navigation, when it passes through tab-scoped session storage. The replacement document removes the payload immediately. Only a reload within 90 seconds can claim it. Claiming deletes the corresponding key in one read/write transaction. AES-GCM binds the payload to the client, origin, endpoint and key identifier. Unclaimed keys are bounded and swept on the next insertion. The feature requires both storage mechanisms and assumes a trusted browser and trusted application code. It does not protect a compromised origin or a copied live browser profile.

When starting a new worker, Drive checks the instance salt, requires an existing enrolled replica and checks the device with Sync before displaying files. A refresh cannot register a user, add a device or bypass a required login. Pending local writes remain encrypted in the replica. Admin checks authorization again on the server. Sign-out, removal or a refused check returns to sign-in. If the server can't answer, the tab offers **Try again** until the original 90 seconds are over. A handoff already claimed for that check is replaced by a new one-use handoff. A browser crash or discarded tab can skip the page transition and require another login. Save unsent editor text before refreshing. A link viewer never gets a handoff. The [refresh checks](../../drive/tests/refresh.spec.ts) cover pending uploads, replay and revocation. The [reconnect checks](../../drive/tests/reconnect.spec.ts) cover lost worker connections and server errors.

Drive discards partial responses and can retry an interrupted, immutable chunk request once within its original deadline. Browser downloads use up to three groups per file. After verified data has arrived, a connection failure can trigger one automatic resume. The reader cancels the remaining requests and probes the new speed from the next byte of the same version. It never retries a verification failure. A persistent outage aborts the save and leaves an existing destination intact.

The worker retries a failed fetch once during startup for GET requests and POST requests carrying an idempotency key. The original timeout still applies. It never automatically resubmits a one-use setup link. If registration was interrupted, sign in again in the same browser profile to [continue with the original account keys](decisions/client.md#implementation-note-client-24-resuming-account-and-root-creation). The [registration tests](../../drive/tests/auth.spec.ts) lose real server replies before checking retries and recovery.

A new browser still needs device approval or the account recovery key after password sign-in. Compare the code and fingerprint on both devices before approving. Recovery leaves other devices enrolled. Review **Devices** and remove any you no longer trust. Removing a device cannot erase data that the device already decrypted.

## Sharing and deletion

The first share moves a file, collaborative document or folder into its
own space with the same confidentiality as its parent. The parent
gets a reference to that space called a mount. The shared item starts
with its current contents and a new visible version history. The original name, position and star on the selected item
belong to the parent mount. Metadata on descendants follows those files.
Treat metadata inside a shared space as visible to members. A folder that
already contains a mount cannot be promoted. Share the outer folder first
if the whole subtree should have the same audience. Parent members retain
inherited access.

### Invite an account

1. Register another account with a [new setup link](../../drive/INSTALL.md#first-account)
   in a separate browser profile. Registration alone grants no access.
2. As owner, choose **Share** on the item, enter the local username or verified provider email and
   choose **Can view** or **Can edit**. **Include version history** is on
   by default. Clear it to share the current contents at approval and
   future updates. Existing grants and links stay unchanged. Choose
   **Create invitation** and give the private invitation to the recipient.
3. In the second account, choose **Shared → Open invitation**. Paste the
   link, select **Check invitation**, then **Accept invitation**. Keep the
   displayed account ID for the owner to compare. The recipient's preview
   omits the history choice.
4. As owner, return to **Manage access**, select **Refresh access → Review
   request**, compare the account ID with the recipient and verify the
   permission and history choice from the signed invitation. Select
   **Grant access**. Keep this tab open until sync finishes. Withholding
   history requires a fresh checkpoint. Earlier named document versions
   [remain private on devices that saved them](document-checkpoints.md#grants-without-history).
5. For a database created before a grant without history, an existing
   editor must open the earlier copy under **App data** and select
   **Share current rows → Confirm sharing** to publish its visible rows
   and schema to current members. The earlier copy stays read-only.
   Earlier deletions and alternative conflict choices stay private.

### Share a view-only link

Choose **Share → Create view-only link** on a photo. Open the entire link
in a private window. The fragment contains key material. The app removes
it from the address bar, so keep the original link if you need it later.
The link covers future updates and its keys can unlock retained history
and trashed contents in that space. The viewer shows files and documents.
Hiding other controls in the viewer does not limit what the keys can open.

Choose **Revoke link → Confirm removal** as owner and **Sync now** in the
viewer. The viewer uses an isolated in-memory client and periodically
refreshes a visible page. A network outage can leave a previously verified
preview visible. A refused refresh hides the preview and stops polling.
Resuming requires a successful online access check. Revocation cannot
recall earlier downloads.

### Empty trash

Moving an item to **Trash** hides it from ordinary browsing. Revoke grants
separately through **Manage access** or **Share**. **Restore as…** avoids
replacing a different file of the same name. Old versions can expire
under retention rules even if an entry remains visible in Trash.

While connected, open **Trash → Empty trash** or choose **Delete forever**
on one item. Review the count before confirming. The count includes files
and folders inside a trashed folder. Items trashed separately have their
own entry. Only the owner can permanently delete an item. Trash in drives
owned by other people stays untouched.

If the move to Trash is still syncing, Drive waits briefly for the count.
You can cancel while waiting. If sync takes longer, check **Sync details**
and choose **Check again** when connected. You still need to confirm the
deletion after reviewing the count.

Shared shortcuts have a separate count. Removing a shortcut from Trash
leaves its target and permissions intact. Under **Shared**, you can restore
the shortcut or use **Manage access** to revoke a link.

The [SDK](../../crates/fsync-client/src/trash.rs) checks the confirmed
selection against the signed log. It processes up to 64 entries at a time,
children first. After a conflict or interruption, sync and check Trash
again. Completed pages remain deleted. An unfinished request may still
complete at its original log position. It cannot overwrite a later restore.

When an upload has exhausted the quota, you can still move an unrelated
file to Trash and empty it. Pending uploads are preserved. A pending change
to the selected file or one of its children must be resolved first.
Space may become available only after the host runs storage maintenance.

Drive can no longer restore discarded files. Sync releases their retained
file versions in the same transaction. Duplicate data stays while other
files reference it. New thumbnails, search text and Office PDF previews
are released with the file version. Signed log entries, document snapshots,
previews published as independent application objects by older releases,
previous downloads and backups have separate lifetimes.
See [owner-confirmed deletion](../../PROTOCOL.md#86-owner-confirmed-trash-deletion).

## Limits to test with your workload

| Area | Current behavior |
| --- | --- |
| Connectivity | An unlocked tab can stage changes during an outage. The app needs the server to load or sign in. Closing the tab stops sync. Use **Sync details → Retry sync** on reconnect. |
| Local storage | The ordinary encrypted cache targets 128 MiB, or 8 MiB when the worker lacks storage estimates. [Offline selections](offline.md) have a separate 1 GiB budget shared by files, documents and [app data](sqlite.md). The local replica, checkpoints, pending uploads and replacement copies require additional space. Browser quotas and eviction can still prevent or remove a copy. |
| Recovery | Use **Sync details → Export** where available before discarding a blocked change. [Document drafts](documents.md#stale-writes-and-recovery) export as JSON. [Stream drafts](streams.md#sharing-history-and-recovery) can contain raw application data. Keep exports private. A removed device can also export staged data before clearing its replica. |
| Browsing | Directory pages contain up to 128 entries. The browser stops collecting a large listing or scan at about 100,000 entries. Recent, Starred, Shared, Trash and name search scan local metadata. Link search filters the current folder. |
| Text | UTF-8 previews and edits up to 1 MiB. The editor preserves a BOM and a consistent line ending. Mixed endings or invalid UTF-8 disable editing. CSV and TSV use the first row as headings. Filter, page and sort the preview without changing the original order. **Edit** opens a cell grid with row and column controls, undo and a switch to the source text. The grid supports 20,000 records, 128 columns and 100,000 cells. Larger tables get a partial preview and text editing. No formulas or HTML are evaluated. |
| Collaborative documents | [Bounded notes](documents.md#limits-and-checks) with a 512 KiB limit each on updates and encoded visible state. Text and ZIP exports include the text, fields and list. They omit styles and revision history. |
| Markdown and source | Choose **New Markdown file** to write with a live preview or switch between writing and reading on mobile. Search and copy the source, including HTML. Markdown renders escaped text and never loads outside images. If its preview fails to start twice, read the source and choose **Retry preview** to try again without reopening the file. Rich Markdown and formatted JSON have a 512 KiB limit and fall back to source for complex files. Formatting JSON preserves number tokens and duplicate keys. |
| Books | EPUB follows the spine and uses local images. Select a section, follow an internal link, change text size or switch to a paper background. The text reader omits scripts, remote assets and publisher styles. It supports UTF-8 XHTML up to 2 MiB per section. CBZ uses a numbered image viewer. DRM-protected books require their own app. |
| ZIP | Browse folders, search by path or download a selected file. The browser reads an index and requests entries by range. It supports single-volume ZIP and ZIP64 with UTF-8 names, up to 10,000 entries, a 4 MiB directory and 64 MiB per extracted file. Stored and Deflate entries are supported. Password-protected entries require a desktop tool. |
| Apple documents | Pages, Numbers and Keynote can include a preview image or a Quick Look PDF. Drive shows these embedded previews up to 32 MiB. Download the original to edit or to view a file with no embedded preview. |
| App data | SQL executes inside the browser worker. Imports are limited to 32 MiB and must pass [schema checks](sqlite.md). A database belongs to a space. Uploading a SQLite file through **Upload** stores ordinary bytes. Use **App data → Import SQLite** for synchronized rows. |
| Media | Supported images below 32 MiB and image thumbnails below 2 MiB. Audio and video use on-demand encrypted range reads. Without service workers, the player can buffer up to 128 MiB in a temporary local blob. Browser codec support still applies. |
| [Office and PDF](office.md) | Read PDFs up to 512 MiB. Open DOCX, XLSX, PPTX, ODT, ODS and ODP files up to 64 MiB. Quick edit changes existing text or cell values. The optional full editor runs in the browser. Saves add complete versions, with local draft recovery and conflict copies. |
| Transfers | Folder uploads skip empty directories. A ZIP collects up to 256 MiB and 10,000 paths in memory. Individual downloads over 64 MiB use a writable file picker when supported. The [transfer test](../../drive/tests/transfer.spec.ts) exercises a real browser file stream, interrupted saves and retries. Other downloads buffer the file in browser memory. |
| Platforms | Use a [secure browser context](../../drive/INSTALL.md#browser-and-offline-access) with IndexedDB, Web Locks, Web Crypto, module workers and WebAssembly. [Drive for Mac](../../macOS/README.md) connects a SwiftUI file browser and a selective Finder mirror to the same encrypted My Drive space. |

## Checkpoints and compatibility

A signed checkpoint covers one space, including parent mount entries. Shared contents have their own checkpoints. A client can recover from a retained checkpoint and verify later batches after the server removes an older log prefix. During truncation an idle client can reuse a successful retention answer for 30 seconds. A position or boundary change, a new keyring index or a remote page fetch requires a new check. The cache is in memory only.

Drive enables the [compact page extension](drive-storage.md). The generic Sync client writes v1 by default. Close old tabs before upgrading and keep all devices on a compatible build. A newer unsupported compact version should trigger a client update, without an objection to an otherwise valid checkpoint. The billion-node results measure storage-engine costs. Browser listings have the separate limits above.

## Verification beyond the browser

Run `./drive.sh proof-web` for the [browser recovery test](../../drive/tests/checkpoint.proof.ts). A [test-only host](../../crates/drive/src/browser_proof.rs) uses the same HTTP router as the normal server. Playwright sends commands over the child process's stdin. The host checks the signed checkpoint against the head, advances an isolated clock by 91 days and calls the normal maintenance workers. It checks both the first retained sequence and the physical absence of log records. A fresh browser then recovers, compares a 1 MiB file with its original bytes and makes a new edit. After reopening, the profile must show the retained checkpoint and the next revision.

The second test closes a tab before its upload reaches the server, then
delivers the saved request once. Another device verifies the file, adds
an unrelated write and signs a snapshot. After the same 91-day cleanup,
the returning browser can export its draft but cannot prove which revision
accepted it. **Retry sync** must leave the server revision unchanged.
Set `DRIVE_TEST_ROLLBACK_WEB` to the absolute path of the verified
`9f555ee` web assets to repeat the retry and export with that older
client. The test checks that an unrelated upload advances the revision
exactly once and that reopening the new build still returns the original
bytes. The [image checks](../../deploy/images/test-upgrade.sh) exercise
this variant automatically.

Run these commands from the repository root with the
[build prerequisites](../../drive/INSTALL.md#host-prerequisites-and-commands).

```sh
./drive.sh proof
cargo run --quiet --locked -p fsync-e2e --example protocol
./drive.sh test-wasm
./drive.sh test
./drive.sh test-compose
```

- **Native Rust.** The [recovery proof](../../crates/fsync-e2e/tests/e2e/checkpoints.rs)
  checks log truncation and returning devices. The [protocol demo](api-coverage.md)
  requires successful calls to all 39 HTTP routes and the WebSocket upgrade
  against a disposable local server.
- **WebAssembly.** The Node.js stage runs the client, documents, SQLite,
  Prolly tree and file tree tests. It requires Clang with WebAssembly
  support and `llvm-ar`. The [portability report](portability.md) includes
  raw Cargo commands and the separate ARM64 Android and iOS type checks.
  Those checks do not link a mobile app or exercise a physical phone.
- **Browser and deployment.** The full `test` command includes the Node.js
  stage. It runs [Playwright](../../drive/tests/) against the bundled native
  executable. Coverage includes [offline edits](../../drive/tests/offline.spec.ts),
  [documents](../../drive/tests/documents.spec.ts), [SQLite](../../drive/tests/sqlite.spec.ts),
  [access changes](../../drive/tests/sharing.spec.ts) and
  [restart and backup recovery](../../drive/tests/devices.spec.ts).
  Plaintext marker checks cover specific flows and strings. They cannot
  establish absence of all leakage. The separate [Compose test](../../drive/tests/compose.smoke.ts)
  exercises WebSockets, container replacement and downloads over loopback
  HTTP and proxied HTTPS. See the [verification record](drive-verification.md)
  for the tested configurations.

## Reading sync activity

Open **Sync details** in the toolbar. The header and the dialog use the
same status. Each queued change has its own stage, so you can tell which
items are waiting for an earlier change, for permission, or for the server
to confirm a signed batch. A local write remains on that browser until
publication. Keep a separate copy before clearing browser data.

Upload and download tiles count encrypted chunk bodies in this session,
across all spaces. They exclude protocol headers, log traffic and presence.
The five-second rates count incoming bytes while streaming and outgoing
bytes once the host confirms a chunk. Short transfers can show a recent
rate after completion. A small change that updates only the log can sync
without transferring any chunks.
