# Sync browser SDK

This package runs the Rust Sync client in a browser worker. It includes
the worker scripts, WebAssembly module, JavaScript and TypeScript declarations.
It has no runtime npm dependencies.

For Vite, install the local package archive and import `openSync` from
`"@fsync/browser"`. For a static site, copy the entire directory to `/sync/`
and import from `"/sync/index.js"`. Keep all assets on the app origin.
Serve WebAssembly as `application/wasm`. Use HTTPS or a loopback development
origin. No Drive service is required.

Register the app's origin and client ID on your Sync server. Provide your
application's identity and sign-in token callback when opening the replica.

```js
import { openSync } from "@fsync/browser";

const sync = await openSync({
  origin: "https://sync.example.com",
  clientId: "music-web",
  namespace: "org.example.music",
  account: signedInUser.id,
  label: "Music on this browser",
  getToken: fresh => session.getToken(fresh),
});

const state = await sync.begin();
if (state.phase === "ready" && state.access === "primary") {
  const space = await sync.space("Library");
  await space.put("/music/live.flac", file);
  await space.flush();
  await space.readTo("/music/live.flac", await output.createWritable());
}
```

The app supplies the signed-in account, session, file and output handle.
For a single Sync login or OIDC exchange, record `const start = Date.now()`
before the request. Import `fromLogin` and set
`getToken: fromLogin(grant, start)` with the returned token and lifetime.
This stops sending an expired grant during a long transfer. If your
app provides its own callback, return `null` when no valid grant is
available. A request with `fresh` requires a new interactive sign-in.
The callback has 30 seconds. If it needs longer, return `null`, ask the
user to sign in and open Sync again after the `SignInRequiredError`.
If the callback rejects or takes too long, `onTokenError` receives the
error and an enrolled device can still open its local data or renew its
session by itself.

On first use, handle recovery setup or approve this device from another
client before opening a space. The SDK requests full account access, but
the user can allow only the app's own data. Check `state.access` once the
device is `ready`: `primary` opens every space of the account and `own` only
those created with this device's separate key. If your app needs `primary`,
say so before you show the pairing code. To change an `own` device, the user
removes it in Drive. Then handle `removed` below and request approval again.
Never log recovery or sign-in material.
Keep the account, namespace, client ID and origin stable across reloads.
If a worker closes or crashes before it confirms a write, the caller gets
`UnknownOutcomeError`. Reopen the device and check its data and pending
writes before you repeat a change. The worker may have saved it already.

If `begin` returns `removed`, call `sync.exportPending(write)` for each
`sync.pending()` write with a nonzero `files` count. The others have no
content to export, such as a new folder, a move or a deletion. A SQLite
change is exported as raw `unsynced-change.bin` data. The SDK cannot
import it again. Then call `sync.forgetRemoved()` and open Sync again to
enroll a new device.

Only a current sign-in can confirm that a device was removed. If `begin`
rejects with `SignInRequiredError`, sign in and open Sync again. The
local data stays in place. Errors have a stable `name`, such as
`DeviceBusyError` when another tab still holds a device that cannot be shared.

`put` completes at the durable local save. `flush` additionally waits for
the space's writes on the server. Keep the client open for background
sync and call `await sync.close()` when finished. For a selection, use
`putMany` and `readManyTo`. For small files Sync can fetch the revision
passed to `open` while the destination opens. A download closes its
writable stream on success and requests an abort on failure.

For independent files, start several `space.put` calls with `Promise.all`.
The SDK can send small writes together. Each keeps its own receipt.
Use `putMany` if the selection must succeed as a unit. When the server
confirms a small commit, `onEvent` can receive a `usage` event for
the same space and sequence. It carries the account plan and byte
counts as decimal strings, so an app can refresh its storage meter.

See `docs/impl/transfers.md` in the Sync source tree for enrollment,
progress, offline use, immutable blobs, SQLite and native apps.
The file-only build omits SQLite. Review `LICENSE.md` before distribution.
