# Run Sync and Drive on separate origins

The Sync API handles identity, storage and realtime connections. The Drive site serves only static Svelte and WebAssembly files. It needs no database, keys, service credential or network connection to the API. The user's browser connects directly to both. A Drive upgrade or restart leaves existing clients connected to Sync.

For a small installation, [one executable](../drive/INSTALL.md) or the [default Compose project](../deploy/compose/README.md) still serves everything at one address. The separate images are useful when several applications share one Sync service.

## Start two services locally

```sh
docker compose -f compose.yaml -f deploy/compose/split.yaml up -d --build --wait
docker compose -f compose.yaml -f deploy/compose/split.yaml exec -T drive cat /run/sync/admin/token
```

Open [Sync admin](http://127.0.0.1:8080/admin/) to issue an invitation. Follow it on [Drive](http://127.0.0.1:8081/). The existing `drive` service runs the API to preserve volumes, backup commands and database settings. Only `drive-web` serves the Drive site. Use the same two Compose files with subsequent commands. For a test alongside a real installation, choose a different Compose project name and unused `DRIVE_PORT` and `DRIVE_UI_PORT` values.

## Public URLs

Terminate TLS at the reverse proxy, preserve Host, support WebSocket upgrades, disable caching for API responses and keep callback query strings and credentials out of logs. For example, set these values for Compose.

```dotenv
FSYNC_PUBLIC_URL=https://sync.fsync.cloud
DRIVE_PUBLIC_URL=https://drive.fsync.cloud
FSYNC_BROWSER_APPS='[{"origin":"https://notes.fsync.cloud","clientId":"notes-web"},{"origin":"https://music.fsync.cloud","clientId":"music-web"}]'
```

| Address | Upstream | Paths |
| --- | --- | --- |
| `sync.fsync.cloud` | API on port 8080 | `/.well-known/fsync.json`, `/v1/*` including `/v1/realtime`, `/invite/*`, legacy `/drive/*` identity paths |
| `drive.fsync.cloud` | Drive web on port 8081 | `/`, `/assets/*`, `/drive-media.js`, `/office/v1/*`, `/link/*`, `/join/*`, `/drive/oidc/callback`, `/drive/oidc/connect` |

Restrict `/admin` and `/admin/*` to operators. Only health probes need `/healthz` and `/readyz`. To place both services behind one origin set both URLs to that origin, route the Drive web paths above to the web service and send the remaining traffic to Sync. The separate admin bundle keeps its assets under `/admin/assets/`.

Keep the two exact Drive callback paths ahead of any legacy `/drive/*` API route. Serve `/drive-media.js` from the root of the **Drive origin** as JavaScript with `Cache-Control: no-store`. The browser handles `/.drive-media/` requests locally, so there is no media upstream to configure. Serve `/office/v1/*` from Drive, including the installation mode and editor frame. Preserve the response headers and avoid rewriting missing assets to the HTML landing page. The same routes apply to a [local Office mirror](impl/office.md#local-mirror).

`FSYNC_PUBLIC_URL` is the canonical API origin in discovery, native client configuration and protocol proofs. Set it on both services. `DRIVE_PUBLIC_URL` is the browser address in setup invitations, sign-in callbacks and shared links. The static server pins the API and WebSocket endpoints in the page and worker content security policy. URL parameters never choose the server. Changing the Drive address leaves browser storage, local keys and unsynced work behind. Finish syncing, save recovery keys and plan for re-enrollment before moving users.

## Add a first-party browser app

Use the [standalone browser SDK](impl/transfers.md#browser) to open the
device, save files, read application blobs and synchronize SQLite data.
The application provides the sign-in UI and a token callback.

Register the exact origin and a unique client ID in `FSYNC_BROWSER_APPS` on Sync. The Drive client is registered automatically as `drive-web`. Use HTTPS outside loopback. Wildcards, paths, duplicate names and ambiguous registrations fail startup. An allowed origin can send requests to the public protocol and browser identity endpoints. It receives no administrator permissions. Origin checks constrain browsers. A native request can set its own headers, so authorization still requires credentials, device proofs and space permissions.

1. Use the app's own client ID and namespace. Read `GET /v1/identity/config` for the instance salt and enabled sign-in methods. Send credential-free CORS requests with redirects disabled and bearer credentials only in the protocol's explicit headers.
2. For provider login, register the exact `https://notes.fsync.cloud/sync/oidc/callback` on the same provider client. Each extra app uses its own origin with the `/sync/oidc/callback` path. Drive retains its `/drive/oidc/callback` path. Keep native client IDs separate.
3. POST JSON to `/v1/identity/oidc/start` with an optional invitation code in `invite`. Keep `state` and `browser` in the initiating tab and visit `url`. Check the returned state, clear the callback URL, then POST `state`, `browser`, `code` and the provider's `iss` if present to `/v1/identity/oidc/finish`. Use the short-lived grant with the Sync client. See the [Drive flow](../drive/src/oidc.ts) and [OIDC guide](oidc.md).
4. For local login, derive the instance-specific credential using the [credential helper](../crates/fsync-web/browser/store.ts) with the [same derivation domain](../drive/src/store.ts) and POST `username`, `credential` and an optional `invite` to `/v1/identity/login`. Never send the password or local unlock key. POST `token` to `/v1/identity/logout` on sign-out.
5. Each origin has its own encrypted replica and device keys. Pair a new browser or recover it using the existing account. Only trust first-party code at these addresses. Code served by a client origin can access the data its user opens there.

## Build without Docker

Run `./drive.sh build`, then `(cd drive && npm run build:admin && npm run build:drive)` and `cargo build --locked --release -p drive-web`. The API can run by itself with no web build, using `cargo build --locked --release -p drive` and `target/release/drive --api-only`. Add `--web drive/dist-admin` for the operator UI. Start the static service with `target/release/drive-web --web drive/dist-drive`. Supply the same public URLs as above. For deployment to static hosting, set the `sync-api` meta tag in the generated Drive HTML, serve that HTML at every Drive page path, serve the correct WASM MIME type and apply the same [response security headers](../crates/drive-web/src/lib.rs). Use immutable caching only for hashed files.

Run `./drive.sh test tests/origins.spec.ts` for the [cross-origin checks](../drive/tests/origins.spec.ts).
