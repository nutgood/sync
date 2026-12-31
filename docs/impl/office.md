# Office files in Drive

Open a DOCX, XLSX, PPTX, ODT, ODS or ODP file. To start from scratch, choose **New Office file**. On narrow screens, open the arrow beside **Upload** to find it. Choose a document, spreadsheet or presentation and give it a name. New files start blank. Quick edit shows prompts in empty fields and leaves them out of saves, previews and exports. New files use [OpenDocument packages](https://docs.oasis-open.org/office/OpenDocument/v1.3/os/part2-packages/OpenDocument-v1.3-os-part2-packages.html). **New document** still creates a [collaborative document](documents.md) with a separate data model.

The first time you open an Office file or choose **New Office file**, Drive starts downloading the full suite in the background. You can type in Quick edit immediately. When the download finishes, choose **Open in Writer**, **Open in Calc** or **Open in Impress** to keep editing the same file with its full menus and toolbars. Your changes, local draft and edit lock follow you. An untouched new file switches automatically.

![An April survey draft opened in Writer with its full menus, formatting toolbar and ruler](drive/office-full-writer.png)

If you started an Office file before installation, use the [Open in Writer button above the draft](drive/office-ready-in-quick.png). If you saved it and closed the tab, reopen the same file and choose **Edit**. You can also [use Quick edit](drive/office-writer.png) again from **File options**.

If you chose **New document**, you can switch to **create an Office file instead** before saving. Drive keeps the name and folder. For an existing collaborative document, choose [Writer copy](documents.md#make-a-writer-copy). This creates a separate, editable .odt file in **My drive** and keeps the original shared document intact.

| Task | How to do it |
| --- | --- |
| Read | Open a file. Use the controls at the bottom to change page, sheet or slide, zoom or fit a whole page. |
| Make a quick change | Select **Edit**. With the full suite installed, choose **File options → Quick edit** for the lightweight editor when available. |
| Format text, calculate formulas or edit slides | Choose **Edit** to use the installed suite. In Quick edit, choose **Open in Writer**, **Open in Calc** or **Open in Impress**. For manual installation choose **Get Office** or **Office settings**. |
| Present | Open a deck and choose **Present**. Use the arrow keys, Space or the on-screen controls. Escape ends the presentation. Slides are static. |
| Download | Download the original, download your changes while editing, or use **File options → Export PDF** in the full layout or editor. A PDF opens as a read-only preview. |
| Find text | Type at least two characters in Drive search. It looks in file names and in the text of available document previews. Choose **Search more** for the next set. |
| Go back | Use **Version history** on the file or preview. Download an earlier version, or restore it as another change. Availability depends on history and retention. |

<p>
  <img src="drive/office-mobile-create.png" width="30%" alt="Choose an OpenDocument file type">
  <img src="drive/office-mobile-docx.png" width="30%" alt="Read a Word document with a table">
  <img src="drive/office-mobile-edit-xlsx.png" width="30%" alt="Quick edit of a spreadsheet showing the total formula">
</p>

## Import older documents and templates

Open the file and choose **Edit a copy**. Pick a name for the new file in **My drive**. The new file has its own permissions and version history. The original stays in its folder, with its existing sharing settings. **Download original** retrieves the exact uploaded bytes.

| Source | Editable copy |
| --- | --- |
| DOC, DOT, DOTX, RTF, OTT, FODT | ODT in Writer |
| XLS, XLT, XLTX, OTS, FODS | ODS in Calc |
| PPT, PPS, POT, PPSX, POTX, OTP, FODP | ODP in Impress |

Drive converts these on your device. Most require the optional Office suite. Flat OpenDocument files up to 6 MiB can also open in Quick edit without the suite. A public link requires a deliberate click to launch the suite for an import. Viewers can download the original. They cannot create files in the sender’s drive.

Conversions can change layout, formulas, animation and embedded objects. Check the copy before sharing it. DOCM, DOTM, XLSM, XLTM, PPTM, PPSM and POTM are limited to a text preview when readable. Drive does not offer conversion of these macro-enabled packages.

## Offline edits and recovery

Open a file and let the editor finish starting before disconnecting. **Make available offline** keeps verified file bytes locally. The full editor download is a separate browser cache. Keep the tab open while offline. Starting a new browser session, installing software and reloading Drive can require the host.

After typing, Drive takes a local snapshot, seals the draft with the account's local storage key and commits it to IndexedDB. Quick edit stores an encrypted base file and replaces only the changed XML parts as you type. The full editor takes complete snapshots at an interval based on size and processing time. For an active spreadsheet cell, press Enter to finish typing. The Save button, Ctrl+S or Command+S, and Close also accept cell input. **Draft saved on this device** means the local transaction succeeded. After a pause, **Save**, or a normal close, Drive queues a new file version. **Saved locally** can still mean uploads are pending. Check **Sync details** before clearing site data or removing this browser. Browser storage can be evicted. An abrupt shutdown before the first snapshot completes can lose the last keystrokes.

- To resume an interrupted edit, reopen the file and choose **Recover draft**. The original remains available until you save. **Office settings** also lists recent local drafts with download and discard actions.
- If another tab signs out, the locked tab can offer a download of its Quick edit changes or the most recent full editor draft. Changes still being captured can be lost. A removed browser can export local drafts after sign-in, before clearing its data.
- Another tab in the same browser can read a document while it is being edited. Only one tab at a time gets its edit lock. Separate devices can edit independently.
- If the head has changed, **Save a copy to My drive** preserves the newer original and saves the draft in the root of your personal drive. If both devices queued edits offline before either saw the other change, check the conflicting heads in **Version history**.
- Office editing is single-user. Quick edit and the full editor save a complete file. Drive does not merge paragraphs, cells or slides inside these formats.

If Office fails to download, you can keep typing in Quick edit and choose **Retry Office** when the connection recovers. A new file or an imported copy opens directly in the editor. Drive queues its preview when you close it.

If the browser reports that it is online and already has the suite cached, Drive can recover from a stalled initial load of a file up to 1 MiB. After eight seconds it replaces the unresponsive frame and retries the original input once using the verified cache. The canvas accepts input only after the load is acknowledged. Drive does not replay saves or active editing sessions. When a save or a large file takes longer than usual, Drive says so and keeps waiting. **Stop** closes the editor and keeps the last captured draft. An encrypted file offers it the next time you open it. For a file in a server folder you can download it, and Drive still saves it if no later edits are missing. If a preview in the background takes too long, Drive starts a new engine when you next choose **Edit** or **Open in Writer**, **Calc** or **Impress**.

Unsaved changes to a file in a server folder exist only in the open tab. If the library can’t be reached, Drive keeps the changes and repeats the save, first after a few seconds and then up to a minute apart, and at once when the browser is back online. If you have to sign in again, it saves them once you have. It doesn’t repeat a save that the server refused, for example because the file changed or the library is full. While Drive asks whether to discard your changes, it saves nothing. A save already under way is stopped unless the server has it, in which case Drive says so.

If the reply to a save in a server folder is lost, Drive reports that it couldn’t confirm it. The next save first finds out whether the earlier one was published, so it doesn’t conflict with your own change. This also holds if that next save is interrupted. If you discard the edits instead, Drive cancels an upload that wasn’t published yet, without holding up the window. An upload it can’t reach expires on the server.

## Preview behavior

The uploading browser builds previews after it has queued the original. Closing that tab early can leave only the original. An installed full editor can generate a PDF for subsequent views. Otherwise the browser can generate a text preview, thumbnail and local search text. A different client can open a file without a preview by reading the original. Link recipients read the current original with their link permissions.

Drive stores previews outside the visible file tree as [derivatives](../../PROTOCOL.md#87-replaceable-file-derivatives) under the source space’s [confidentiality policy](../space-storage.md). The client checks the current version and signed author. A missing author after a checkpoint, a history-free share, a missing object or a stale preview can require reading the original. Use the original for decisions that depend on exact content.

In an end-to-end encrypted space the host sees timing, encrypted sizes, the opaque source version and which of two slots is in use. In a server-readable space the host can also read the preview. Preview bytes count toward storage. Replacing a slot releases the previous preview. Removing the source version releases both slots. Physical reclamation still depends on deduplication and background cleanup. Earlier releases published previews as independent application objects. Those lack a verifiable association on the server and may remain in stream history. Upgrade Sync and all writers before publishing new previews to a shared space so they agree on the checkpoint index format.

Search runs in the unlocked browser. It reads small preview objects in groups of 64. A term stays on the device. Only the first 32,000 characters of extracted text are indexed per preview, with an 80-page extraction limit for PDFs. Some images, drawings, fields and complex layouts contain no searchable text. The search covers available previews. It never sends all originals to an indexing service.

## Host settings

Set `DRIVE_OFFICE` on the service that serves the Drive UI. In a split deployment that is `drive-web`. Keep HTTPS, the original Host header, response security headers and gzip encoding intact at the reverse proxy. The editor uses a cross-origin isolated sandbox, shared memory and WebGL in a worker. Browser or device policy can disable the full editor. Quick edit and ordinary Drive operations still work.

| Setting | Behavior |
| --- | --- |
| `auto` (default) | On first Office use after sign-in, the browser requests four public files directly from `cdn.zetaoffice.net`. The vendor can observe the browser's IP address and normal connection metadata. |
| `ask` | Require explicit installation before contacting the vendor. |
| `off` | Disable the full editor and the installer on this host. Quick edit and PDF viewing remain available. |
| Absolute directory | Download on first Office use from a read-only local mirror. The external installer is disabled. |

When downloading from the vendor, Drive retries a file after half a
second if the connection drops or the vendor reports a temporary failure.
If the browser reports two network errors and at least one attempt
delivered no data, Drive waits two seconds and tries one last time.
Each attempt starts that file from the beginning, so the progress bar
may move back. Drive keeps the other downloads.

Drive stops retrying if it can read a `Retry-After` header. The vendor must
expose that header to the browser for this to work. You can keep working
in Quick edit and choose **Retry Office** when the connection returns.

When a download fails, Drive can keep complete, verified files in the
browser cache. This works with the vendor and a local mirror. Drive checks
the saved files again before it asks for the missing ones. It never saves
an unfinished file. In **Office settings**, choose **Remove partial download**
to clear the saved files and turn off automatic downloads on this browser.
This stops automatic downloads in other tabs too. If you chose **Install
Office** in a different tab, finish or cancel it there first. Drive keeps
a completed installation until you choose **Remove download**.

Sign-in, folder browsing, uploaded-file indexing, PDFs and opening public links never start an automatic download of the suite. Browsers reporting Data Saver wait for an explicit installation. **Cancel** stops a download and disables automatic downloads for this browser. You can change that preference in **Office settings**. Concurrent tabs share the download through a browser lock. If a component is missing, only missing or invalid components are fetched again.

Allow about 251 MiB of browser cache for the optional engine and additional memory while it runs. The cache contains only public engine files. Every load verifies exact lengths and SHA-256 digests against the [release manifest](../../drive/src/office/engine.json). Installation can serve just the current tab if persistent caching fails. **Remove download** in Office settings removes cached components for this Drive origin across accounts. After an upgrade changes the engine, the first start removes the files of the earlier one. Already running tabs can continue using their in-memory copy.

The installer and renderer run in separate opaque frames. The renderer receives a document through a dedicated message channel, with no access to Drive's account storage. Its network policy permits local blob URLs. Macros and document updates are disabled on open. See the [Office host](../../crates/drive-web/src/office/mod.rs), [document loader](../../drive/src/office/document.js) and [browser isolation requirements](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Cross-Origin-Embedder-Policy). A browser still trusts the code served by its Drive origin.

### Local mirror

From a source checkout with Node.js 24, choose a new directory outside the repository and private data volumes. The installation command verifies every file before publishing the directory. It doesn’t download anything if that directory already contains files, and it gives up when a download makes no progress for a minute. It fails if the vendor rotates the files at its latest URL to a different build. For reliable installations, keep a separate backup of the matching mirror. The [vendor examples](https://github.com/allotropia/zetajs) use a moving download URL. An old release can stop matching a new build. The optional second argument accepts a saved mirror or a directory of the uncompressed components. For example, `./drive.sh office "$HOME/sync-office-restored" "$HOME/sync-office-v1"` rebuilds the mirror without contacting the vendor.

```sh
./drive.sh office "$HOME/sync-office-v1"
export DRIVE_OFFICE="$HOME/sync-office-v1"
./drive.sh
```

With Docker Compose set `DRIVE_OFFICE_DIR` to the absolute host directory. Append the profile for your deployment to your normal Compose files. The first example uses the combined host and the second uses the split deployment. Use one configuration consistently for the lifetime of the project.

```sh
export DRIVE_OFFICE_DIR="$HOME/sync-office-v1"
docker compose -f compose.yaml -f deploy/compose/office.yaml up -d
docker compose -f compose.yaml -f deploy/compose/split.yaml -f deploy/compose/office-split.yaml up -d
```

With [Helm](../../charts/sync/README.md), populate a separate PVC with the four gzip files at its root. All Drive replicas must be able to read it. The chart mounts the claim read-only. Apply these values with the rest of your release settings.

```yaml
web:
  office:
    mode: local
    existingClaim: drive-office-v1
```

To disable the full suite set `web.office.mode` to `"off"` and leave `existingClaim` empty. To verify the deployed mode, GET `/office/v1/mode` on Drive. The body is `auto`, `ask`, `off` or `local`.

### Components and sources

The standard images omit the optional Office binaries. The browser code uses [ZetaJS](https://github.com/allotropia/zetajs#readme) and [PDF.js](https://mozilla.github.io/pdf.js/). See **Office settings → Components and licenses**. The ZetaJS project lists the sources for its optional distribution, including [LibreOffice](https://git.libreoffice.org/core/+/refs/heads/distro/allotropia/zeta-24-2), [Emscripten](https://github.com/allotropia/emscripten/commits/fixed-3.1.65), [Qt](https://github.com/allotropia/qt5/tree/5.15.2%2Bwasm) and [Qt Base](https://github.com/allotropia/qtbase/tree/5.15.2%2Bwasm). Before redistributing those binaries, check the terms of the exact build, retain its notices and arrange any required access to corresponding source. Consult the [Mozilla distribution FAQ](https://www.mozilla.org/en-US/MPL/2.0/FAQ/) and [Qt licensing guidance](https://www.qt.io/development/open-source-lgpl-obligations).

## Reading PDFs

Use **Find in PDF** or Ctrl/⌘+F to find the next matching page. Shift+Enter searches backwards. Drive shows selectable text and highlights the first match on that page. Use **Page layout** to switch back, enter a page number below the document to jump, or rotate the view. Rotation leaves the original unchanged. Scans need an embedded text layer for search. Drive does no OCR.

PDFs up to 512 MiB can be opened. Above 2 MiB the viewer asks Sync for verified byte ranges, including when opening a view-only link. It reads the index and the objects needed for the requested page. Embedded images, fonts and a document-wide search may require many additional ranges. For these larger files only the first page contributes to the background text index. Opening another revision starts a new reader. If the connection fails, the open document keeps its page and offers **Retry**. It also continues by itself when the browser is back online.

## Limits and verification

- The Office editor accepts files up to 64 MiB. The package reader checks paths, duplicate names, declared lengths and checksums, and limits unpacked data to 192 MiB and 6,000 entries. It rejects DTDs, XML entity declarations and unsupported packages. Use the original download for password-encrypted files. Files identified as signed, macro-enabled or protected have at most a text preview.
- Quick edit changes existing text and cell values. It preserves unrelated package parts. The lightweight view approximates pages and omits graphics. Formula cells are read-only and can show cached values before editing. A changed input clears cached results across sheets. Open the full suite to recalculate. In XLSX files, dates and times are shown and entered as `2026-01-05` and `18:30`. A number that depends on a locale, such as `1,250`, is refused in a numeric cell instead of being saved as text. A plain number typed over a placeholder such as `n/a` is stored as a number, and so is a date in a date cell of an XLSX file. Cells formatted as text and digits that were already stored as text, such as an ID, stay text. Drive says so when it keeps a number or date as text. Shift+Enter or Alt+Enter adds a line to a cell. Renaming a table heading also updates its table. The heading is read-only here if a formula or slicer uses the name. Some complex documents require the full editor or a desktop app.
- Shared PDF derivatives have a 32 MiB limit. The thumbnail and search text together have a 192 KiB limit. Use the original to verify any converted or exported layout.
- See the [file handler interface](../../drive/src/office/handlers.ts), [preview checks](../../crates/fsync-web/src/drive/previews.rs), [browser tests](../../drive/tests/office.spec.ts) and [isolation tests](../../drive/tests/office-host.spec.ts). Set `DRIVE_TEST_OFFICE_DIR` to a verified mirror to run the optional Chromium installation and offline test. The standard tests use local files and require no vendor download. The [import tests](../../drive/tests/imports.spec.ts) can exercise all 18 formats with that mirror and `DRIVE_TEST_SOFFICE` set to a local LibreOffice executable. They generate disposable examples from blank documents in a temporary profile. Set `DRIVE_TEST_OFFICE_CDN=1` to additionally verify the current vendor package in a fresh Chromium profile.
