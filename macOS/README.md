# Drive for Mac

Drive for Mac is a native SwiftUI client for an existing [Drive installation](../drive/INSTALL.md). Browse **My Drive**, use separate spaces, keep selected files in Finder and edit them with Mac applications. Closing the window leaves sync running in the menu bar.

![Drive for Mac with online-only recordings, several files kept in Finder and a starred folder](../docs/impl/drive/mac.png)

## Try it

Use macOS 27 or later. This is a preview. Start with a disposable account and keep an independent backup. Builds from this checkout use an ad hoc signature by default. They have no Apple notarization ticket.

1. [Build the app](#build-and-test) on the Mac. Copy `Drive.app` to Applications and open it.
2. Enter your **Drive web address**, such as `https://drive.example.org`. Drive discovers the Sync API even if it is on a different host. Check both addresses before continuing. **Advanced** accepts a separate API origin. HTTP is limited to loopback development servers.
3. Use your Drive username and password, or sign in with your identity provider in the system browser. Choose **Open Drive for Mac** on the return page. Self-hosters using SSO must serve the [updated Drive callback](../docs/oidc.md#drive-for-mac). Follow invitations in Drive on the web. On a server that offers a readable home, check the storage disclosure before continuing. The server operator can read the files in that space.
4. For an existing encrypted home, choose **Pair with another device**. In your signed-in browser, open **Devices**. Check the Mac label, pairing code and fingerprint on both devices before approving full access. Alternatively, use the complete recovery key or the recovery text file. Keep it outside Drive.
5. Choose a new or empty folder. The default is `~/Drive`. Start with **Choose what to keep** for a large account. The default keeps existing cloud items online until selected. To mirror everything, choose **All files and new folders**.
6. Add a small file in Finder. Wait for **Uploaded** in Activity and open it in the browser. Rename it there and watch Finder update. Pause sync, edit the file locally, quit and reopen Drive, then resume and check the new version in the browser.

Use **Settings** to change the selection, start Drive at login, review offline folder deletions or reconnect a moved folder. Wait for uploads to finish before disconnecting. Disconnecting removes this Mac’s profile and Keychain item and asks macOS to preserve downloaded files. A new connection needs an empty folder.

## Choose how to use Finder

- **Drive in Finder Locations** uses Apple’s replicated File Provider. With the extension enabled, browse folders and ordinary files, including those outside your offline selection. Open a file to fetch its contents, or right-click and choose **Download Now**. Choose **Keep Downloaded** to pin files or folders. **Allow Remove Download** releases the pin so macOS can reclaim space. Deleting an item moves it to Drive Trash on all devices. Keep Drive running in the menu bar so the extension can reach your signed-in session.
- **Offline folder** keeps a separate copy of the files you choose, even if File Provider is unavailable. Leave the selection empty to avoid duplicate downloads. Files you put here sync back to My Drive.
- **Synced locations** sync files and folders where they already live. Use this for an existing project or a folder on an external disk.

If the location is missing, install Drive in Applications and open **Set up Finder** in the sidebar or **Settings → Finder Locations**. Choose **Open Login Items & Extensions** and enable Drive under **File Providers**. Drive checks again when the setting changes and when you return to the app. If a connection error persists, choose **Try connecting again**. The app browser and offline folder work independently. Removing the location in Settings leaves the offline folder and synced locations alone.

If Finder reports that the Mac is out of space, free local space before trying again. A download needs room for both a temporary copy and the file Finder will keep. If Drive reports that the account is full, free space on the server or ask the administrator to raise your quota.

### Sync a file or folder where it already lives

![Synced locations including a paused external disk](../docs/impl/drive/mac-locations.png)

Choose **Synced locations → Add file or folder** in the sidebar or **Sync in place** in Settings. Review the original path, item count, skipped entries and size. Pick a new name in My Drive and choose **Start Syncing**. You can add several locations, one at a time. Selecting a file syncs just that file, even when another app replaces it during a save. Selecting a folder includes new files and folders added on either device. Neither creates a second copy in the regular Drive folder.

Use the location menu to pause it, reveal the original or stop syncing while keeping both copies. The linked root must stay at the top level of My Drive. Losing a disk, replacing a folder or moving the linked root to Trash suspends that location. Restore the original location to reconnect it. Drive asks before applying local deletions to the cloud. A simultaneous edit leaves a conflict copy next to the original. For a single-file location that extra copy stays local.

Each writable location has a hidden `.drive-local-…` directory for verification, temporary transfers and recovery. For a single file it sits in the same directory as the file. Use **Show Recovered Files** from that location’s menu to find items removed remotely. Recursive scans skip hidden entries. Use **Command-Shift-.** in the picker to select a specific dotfile. Links, nested mounts, protected folders and folders already managed by a file provider are unsuitable sources.

### Try it without a hosted account

The optional **Drive Demo** ZIP contains a separate server with the web app built in. To build it from source, install the [web build prerequisites](../drive/INSTALL.md) and run `./macOS/build-demo.sh`. Unzip `macOS/build/Drive-Demo-<architecture>.zip` and open **Start Drive Demo.command** in Terminal. Keep the Terminal window open. Open the private setup link it prints, create a test account and add a small file. Enter `http://127.0.0.1:47421` in Drive.app and pair with the browser as above. If you already use a Drive account on this Mac, use a separate macOS user for the demo.

The launcher binds only to loopback and ignores deployment environment variables. Press Control-C in Terminal to stop it. The server keeps its test data in `~/Library/Application Support/org.fsync.drive.mac.demo` between runs. Follow the [cleanup steps](Resources/demo.txt) when finished. Drive.app never starts this server automatically.

For a separate web build machine, run `./macOS/build-demo.sh --web-only`, transfer the resulting `macOS/build/demo-web` directory to the same path in a matching Mac checkout, then run `./macOS/build-demo.sh --package-only` there. Use only assets from a trusted build of the same source.

## Files and storage

- **My Drive** lists folders and files regardless of the offline selection. Search by name, sort the columns, star items, rename or move them, and restore from Drive Trash.
- **On This Mac** shows the top-level items kept in Finder. Selecting a folder includes all descendants that can be mirrored. The selection follows item IDs across renames. The checkbox for new items controls what happens when another device creates a top-level item.
- **Online only** means the item is outside the offline folder. With the extension connected, double-click to open it. Press Space for Quick Look, or use **Download a copy** to keep an independent copy. A preview downloads the file to a private temporary directory and removes the copy when closed normally. Adding files inside an online-only folder streams the selected files without syncing that folder to Finder.
- **The offline folder** contains ordinary, readable files. Add a folder by copying it there. Opening a mirrored file launches its associated Mac application. Changes to the local copy sync back to Drive. Moving a file over another one saves a new version of the file it replaced and moves the original item to Trash. When items trade names, one can briefly have a name ending in “(moving …)”.
- **Activity** distinguishes local staging from confirmed uploads. Transfer progress counts file bytes. The upload and download speeds use completed HTTP request and response bodies over a recent window, including metadata. Cached reads may produce no network traffic.
- **Sync issues** includes changes that need review. If two devices edit a file independently, look for a Finder conflict copy and check **Version history**. Save copies to compare edits. Restoring a version creates a new version and retains the previous history. If an edit arrives while you review it, reopen the history before choosing again.

### Spaces and external files

Check the badge beside the folder name for **Server-readable** or **End-to-end encrypted**. A new OIDC login can open a server-readable home on installations that allow this. To open a vault, use **Unlock encrypted spaces**. On the first device, save the numbered recovery file and verify two groups. Additional devices need approval or recovery for encrypted access.

Choose **New space** to create an independent tree. The operator controls which profiles are available. An encrypted vault can sit beside a readable home. For regular files, use **Make a copy** to copy a file across confidentiality boundaries. Read the disclosure before confirming. The original stays where it is.

A [native storage pool](../docs/space-storage.md#native-files) adds a publication indicator next to the badge. Select it to see the stored and published revisions and when the server last checked the external files. Pending uploads from this Mac appear in **Activity**. For a readable space, **Review access** lets an owner with a primary device approve a server writer. **Review import** first shows the configured source, file and folder counts and total size. Approval enables two-way sync with that folder or bucket. External readers follow its own access controls. Encrypted spaces publish opaque protected files and require a Sync client to edit them.

A [folder shared with everyone on the server](../docs/space-storage.md#share-a-mounted-folder-with-everyone) appears in My Drive and in the Drive location in Finder. Open a file to download it. The separate personal mirror skips these shares. If you can edit, changes and deletions also affect the original files on the server. Owners can change who has access in Drive on the web.

### Removals and recovery

In **Trash**, use **Restore** or choose **Restore as** from the item menu to avoid a name collision. **Delete permanently** and **Empty Trash** require a connection and a second confirmation. Review the counts, which include nested files and folders. Removing a shared shortcut leaves the shared files and permissions in place. A late edit received after its folder was permanently removed appears in Trash for a separate decision.

Deletions from the offline folder move items to Drive Trash after a short delay and another directory check online. Turn on **Ask before syncing deletions from the offline folder** in Settings to review every removal. Folders, five or more items, and large fractions of the mirror always require review. One approval covers the reviewed files, even if Drive moves them to Trash in several batches. A file that changes or comes back in the meantime is not deleted. **Restore on Mac** brings the files back instead. A missing disk or a replaced Drive root stops reconciliation. To reconnect the original folder after renaming or moving it on the same disk, use **Settings → Locate moved folder**.

Removing a file elsewhere or making it online-only moves the local copy to **Recovered Files**. View it from Settings and check the contents before removing unneeded copies in Finder. These copies still occupy disk space. The hidden `.drive-local` directory holds this recovery area, the folder identity and temporary downloads. Leave the directory in place.

### Manage devices

Open **Devices** to check connected clients. To approve another Drive installation, start pairing there, then compare both its code and fingerprint with the request on this Mac. Approval grants full Drive access. Use the web app to review requests from other apps. Removing another device stops future access after key updates finish. That device can keep its existing copies. If Drive finds that a device may be the only one able to open some app data, it asks again before removing it. To disconnect this Mac, use Settings. Files stay here, but changes made while Drive was paused or still waiting in Finder never reach the server. Drive warns about both, so resume sync and let it finish first. If another device removed this Mac, or you’re signed out, Drive can’t send its queue. It then saves contents that exist only in the queue to Recovered Files and asks again before it disconnects. If a copy fails, you decide whether to disconnect without it. Recovered Files stay in a hidden folder, so copy what you need before you disconnect.

### Collaborative documents

A collaborative document appears in Finder as a **.txt** file. Open it in a text editor and save normally. Only the text body is exchanged. The document in Drive retains its formatting, fields, list and edit history. Use **New Collaborative Document** (Command–N) to create one on the Mac. Copying a text file out of Drive exports just its body. Adding an ordinary text file keeps it an ordinary file.

Drive merges the edited text with changes made since the file was opened. The same merge works for the offline folder after a restart. Use UTF-8 or UTF-16 with a byte order mark, up to 512 KiB of text. Finder names the reason if a document can’t be saved, and your copy stays on this Mac. Keep the .txt suffix when renaming. If a name is taken, Drive shows a distinct filename for the collaborative document without changing the original name on the web.

### Activity

Open **Activity** (Command–2) to see current transfers and the last 100 local events. Finder fetches, saves, pins and exports appear alongside changes in the offline folder. Online additions and updates are listed separately from downloads. A saved edit is marked uploaded once the queue is confirmed. Clearing this list has no effect on files or their versions.

If the account is full, the upload that doesn’t fit holds up later changes. Free up space, or choose **Cancel upload** next to it. Drive first saves every version that exists only on this Mac to **Recovered Files**, including files saved in Finder’s Locations, shared items and text edits. Collaborative documents are saved as plain text. An edited file then returns to its last version in Drive. If a copy can’t be saved, the upload stays in the queue. Files in a linked location move to that location’s own Recovered Files. For a change that Drive can never apply, for example because its folder was permanently deleted, choose **Recover and remove**. Deleting a new file before it was uploaded also cancels its upload.

### Folders and Finder downloads

Open a folder from the table or expand it under **Folders**. Use Command–Down Arrow to open a selection, Command–Up Arrow to go up a level, or click a folder in the path above the table. **On This Mac** shows the paths to files in the offline mirror, linked locations and the Finder cache. **Some offline** means only part of a folder is available. macOS can reclaim cached file contents unless you choose **Keep Downloaded** in Finder.

macOS repeats a request if Drive’s answer got lost, for example because Drive quit. Drive recognizes the repeat and stores the save or new file once. If a different file arrives under a name that is already in use, Drive keeps the existing file and reports the name as taken, so that macOS can choose another one. If a download breaks off, Drive compares your next save with the contents Finder had before. Document text is merged with the newer version. For other files, or if Drive can’t tell which text Finder has, your edit is kept as a separate **Mac conflict** copy.

Sharing a folder or file on the web gives it a separate space. Drive follows these shortcuts through verified memberships and keeps access rules separate. You can edit items in a writable share and organize them within that space. Manage the shortcut itself, sharing and recovery of trashed shared items on the web. Use Finder for offline access to shared contents. The separate mirror and linked local folders stop at share boundaries. If you share an item that is already in the offline folder, its local copy stays where it is but stops syncing. **Sync issues** lists it until you act. Open the shared item from Drive in Finder’s Locations, then move the old copy out of the offline folder or delete it. Rename the copy to upload it as a separate, private item.

### Scope and local data

One Mac profile connects to one account. Its home, owned spaces and shared folders are available in the app and Finder. Use the web app for rich document controls and older filesystem libraries. Ordinary Office files sync like other files. Packages such as .rtfd bundles sync as folders. The Mac app syncs file contents and modification times. Finder tags, extended attributes, ACLs and package-specific behavior do not round-trip.

Use a dedicated local volume. Avoid nesting Drive under another sync tool. Drive skips dotfiles, temporary Office lock files and partial browser downloads. Symlinks, hard-linked files, nested mounts, unsafe names, items without read permission and names that collide under case or Unicode normalization can require attention. **Sync issues** names each one, and other files continue to sync. The mirror checks full directory listings and scans file metadata. Size the offline selection for the Mac’s disk, network and memory.

The signed [Rust helper](../crates/drive-desktop/src/lib.rs) uses the same Sync client and file format as Drive on the web. It communicates with Swift over pipes. It holds an exclusive lock on the local profile. Finder events trigger reconciliation, with a periodic scan to catch missed changes. The login Keychain stores a per-profile wrapping key. The helper protects replica values with that key. Cached chunks use the space’s format. A server-readable space can also leave readable bytes on this Mac. The mirror index under `~/Library/Application Support/org.fsync.drive.mac` includes account details, local paths, file metadata and recent activity in readable form. Access to the signed-in Mac account gives access to local files, temporary previews and recovery copies.

## Build and test

Install Xcode with the macOS 27 SDK or later, a stable Rust toolchain and Python 3.9 or later. From the repository root, run

```sh
./macOS/build.sh
DRIVE_DESKTOP_BIN="$PWD/macOS/build/Drive.app/Contents/Helpers/drive-desktop" ./macOS/test.sh
```

The build creates `macOS/build/Drive.app`, a disk image, a ZIP and a SHA-256 file for the current architecture. The script verifies the signature and disk image. Set `DEVELOPER_DIR` for a non-default Xcode location or `JOBS` to limit compilation.

The test script can also run alone with a debug helper. It starts a loopback server with temporary accounts and uses a test key in place of the login Keychain. The SwiftUI tests exercise a real folder watcher, a file larger than 32 MiB, a paused restart, selective sync, preview cleanup, version restores, moving the root, Trash and a second client that checks the resulting bytes. Set `DRIVE_SNAPSHOT_DIR` to an existing empty directory to save offscreen test views. [Browser interoperability tests](../drive/tests/desktop.spec.ts) run separately with `./drive.sh test tests/desktop.spec.ts` on Linux or macOS.

Build and test scripts check the actual SDK recorded in the app, helper, File Provider and test executables against the SDK selected by Xcode. The minimum macOS version stays at 27.0. Window captures include the native title bar, toolbar and search field. Panels and menus use their content bounds. These captures run without showing a window or recording a desktop. macOS may flatten glass and keep some controls inactive when rendering offscreen.

The regular tests exercise the extension through a restricted XPC connection and verify edited bytes from a second device. They never register a Finder location.

To test Finder itself, build the app in a disposable Mac login session. Open **System Settings → General → Login Items & Extensions → File Providers**. Run `./macOS/test-finder.sh --temporary-domain` and watch the terminal. If macOS asks for approval, enable only the **Drive test** entry with the eight characters shown in the terminal. Each run creates a new identifier. The probe allows 48 seconds for approval and connection, including retries. If time runs out, it reports whether it still needs approval or the last connection error it saw.

The probe checks that listing a folder leaves online files on the server. It opens a file, uses **Download Now**, and verifies edits made while Drive is running and while it is paused. When the test finishes or times out, it removes its own temporary location. Check for `Verified no temporary domain remains` in the terminal.

Interactive release checks still include real Keychain prompts, system browser redirects, Quick Look, Finder permissions and login items. The [Mac workflow](../.github/workflows/macos.yml) builds ad hoc artifacts and exercises the bundled helper without release credentials.

### Measure Finder refresh time

Run this from the repository root on a Mac or Linux machine. It creates a temporary account and two local SQLite catalogs. It never registers a Finder location.

```sh
cargo test --release --locked -p drive-desktop --lib benchmark_finder_refresh -- --ignored --nocapture
```

The test edits one file in libraries with 102, 1,020 and 10,200 entries. It reports the time in microseconds to update the catalog and read the changes. It alternates which catalog goes first and checks that both return the same file and folder versions. The timings exclude initial setup, the upload and the macOS notification delay.

For a small group of file changes in one folder, Drive can reuse the rest of the catalog. It checks new names against siblings and updates the versions of all parent folders. Moving or deleting a file can require a full scan. So can a mounted space, a new checkpoint, a name collision, an unsupported item or a hidden name in the affected folder.

## Sign a Mac release

For distribution outside the Mac App Store, install your team's [Developer ID Application certificate](https://developer.apple.com/help/account/certificates/create-developer-id-certificates/) and its private key. Set the ten-character team ID in the release shell.

```sh
export DRIVE_SIGN_TEAM=YOURTEAMID
./macOS/build.sh
```

The build selects a valid Developer ID Application identity for that team and verifies the team on the Finder extension, helper, app and disk image. If several match, choose the full SHA-1 fingerprint from `security find-identity -v -p codesigning` and set `DRIVE_SIGN_IDENTITY` to that value. A missing or ambiguous match stops the build. Without a team, `DRIVE_SIGN_IDENTITY` still allows local signing of the app and its components.

Signing runs locally. The build requests secure timestamps and never submits the software to Apple for [notarization](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution). Keep signing keys and credentials outside the checkout.
