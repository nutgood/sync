# Self-host Drive

Drive serves the Svelte app, Rust WebAssembly client, sign-in service and
Sync API from one process. Pick one way to run it. The local examples use
`http://127.0.0.1:8080` by default. Only one can use that port at a time.

| Starting point | First launch | Default server storage |
| --- | --- | --- |
| [Standalone executable](#standalone-executable) for your host | Run `./drive` in a private working directory. | `drive-data` in that directory |
| [Source checkout](#host-prerequisites-and-commands) with Rust, Node.js and LLVM | Run `./drive.sh` from the repository root. The first build needs network access. | `drive-data` in the repository |
| [Docker Compose](#docker-compose) with a source checkout | Build and start the service, then run the invite command below. | PostgreSQL 19 and named Docker volumes |
| [Kubernetes with Helm](../charts/sync/README.md) | Install the chart, port-forward and open Sync admin. | PostgreSQL 19 via CloudNativePG and a separate file PVC |

## First account

1. Start the server in a private terminal. Open the one-use setup link
   printed on first launch. For Compose or Kubernetes, create a link in
   [Sync admin](../docs/admin.md) or run the invitation command from the
   relevant installation guide.
   Use the exact host and port printed. To connect from a phone, set up
   [HTTPS](#https-and-other-devices) before registering.
2. Choose a local username and a password of at least 12 characters.
   Save the recovery key somewhere private outside Drive. Select
   **I saved my key** and confirm the two requested groups. Keep the
   password too. There is no email reset.
3. Select **Add sample files** on the empty drive and follow the
   [two-browser walkthrough](../docs/impl/drive.md#try-it-in-two-browsers).
   Stop a native server with Ctrl-C.

To connect [Drive for Mac](../macOS/README.md), enter the Drive web origin in the app and approve the Mac in **Devices**. For [SSO](../docs/oidc.md#drive-for-mac), update the Drive web app first. The Mac can discover a separate Sync API from the website.

Treat setup links like passwords. Avoid recording terminal output. To keep
them out of service logs, start with `./drive.sh --no-setup` and issue a link
from another terminal with `./drive.sh invite`. Substitute `./drive`
for the bundled executable. Registration links expire after 24 hours. Run
`invite` again if you lost a link or need another account. Sharing
an item with an account is a [separate action](../docs/impl/drive.md#sharing-and-deletion).

Before the first registration, a restart with automatic setup enabled
replaces the printed bootstrap link. Later starts never print one
automatically. The separate `invite` command works with a running or
stopped instance. Point it at the same data directory. It defaults to
the last origin the instance used. Set `DRIVE_PUBLIC_URL` or pass `--url`
to override it.

If setup loses its connection, keep this browser's site data. Try signing
in with the username and password you just chose in the same browser
profile. The server may already have used the setup link. If the account
was created, Drive will resume recovery key confirmation. If the request
never reached the server, choose **Return to setup** and submit again.
After closing the page, reopen the original setup link instead.

## Browser and offline access

Use a current browser with Web Crypto, Web Locks, WebAssembly, module
workers and IndexedDB. The app needs a secure context. Loopback HTTP works
on the same machine. Use HTTPS elsewhere. The host supplies the code that
handles your keys, so choose a trusted host and proxy.

Choose one browser origin and keep it stable. The server checks Host and
Origin, and browsers isolate their device keys and staged changes by origin.
Switching between `localhost` and `127.0.0.1`, ports, or HTTP and HTTPS
can require a new device approval. Drive lowercases the host and removes
the default HTTP or HTTPS port when it generates links. Current browsers
let several tabs share the same unlocked device. Signing out locks every
tab for that account. A browser without shared workers can still open the
account in one tab. Use separate profiles for a two-device demo.

Refreshing a signed-in tab reopens the current account without another
password prompt. Pending writes stay in the encrypted replica. Finish
saving any open editor before reloading. Signing out locks the device.
A new tab, an expired or revoked session, or a browser that blocks local
storage can require another sign-in. See [refresh behavior](../docs/impl/drive.md#refreshing-a-tab).

Sign in online. Use **Make available offline** for files, folders and
collaborative documents. For a [database](../docs/impl/sqlite.md#prepare-for-disconnection),
open it in **App data** and select **Keep database offline**. Check
**Offline files** before disconnecting and keep the unlocked tab open.
Reloading, signing in and opening a new link require the server. Closing
the tab stops sync. Reconnect and check **Sync details** before clearing
site data, changing origins or deleting the browser profile. A browser
that evicts site data can lose unsent edits. See
[offline storage and limits](../docs/impl/offline.md).

## Play video and audio

Open a supported recording to play or seek in the browser, including from a view-only link. Drive reads and verifies the portions the player requests. Opening a recording does not require saving it or waiting for the full transfer. A player can buffer ahead, request the end of the file for its index, or eventually read the whole file. **Download** still saves a separate copy.

Serve Drive over HTTPS or loopback. Allow service workers on the Drive origin and serve `/drive-media.js` directly from the web image without caching or redirects. Keep the default Drive headers. The worker handles playback in the viewing tab, with a fresh URL per preview. It holds no session keys or persistent media cache. API traffic continues to use the configured Sync origin. Closing the viewer cancels outstanding reads. If another device replaces the file while you seek, reopen it to switch revisions.

Playback depends on browser and device codecs. For a file the browser cannot decode, use **Download** and a local player. The server does no transcoding.

## Office files

Drive includes PDF previews and lightweight editing for DOCX, XLSX, PPTX, ODT, ODS and ODP. The optional full editor runs on the user's device. By default, the browser downloads the editor directly from the vendor on first Office use. Set `DRIVE_OFFICE=ask` to require a click before downloading. To serve it from your own host, prepare a directory with `./drive.sh office "$HOME/sync-office-v1"` and set `DRIVE_OFFICE="$HOME/sync-office-v1"` on the web service. Set `DRIVE_OFFICE=off` to disable the optional suite. The [Office guide](../docs/impl/office.md) covers browser requirements, mirrors, file limits and recovery.

For older Office formats, templates and flat OpenDocument files, see [Edit a copy](../docs/impl/office.md#import-older-documents-and-templates). The new file is private to the importing user until they share it.

## Standalone executable

The bundled `drive` contains the server, Svelte interface, WebAssembly
client, compressed assets, sample files, fonts and icons. Choose a build for
your server's operating system, CPU and runtime libraries. You need a browser
on the client devices. The server can run without a build toolchain, an
Internet connection or a checkout.

From a private working directory, run the executable. On first start, open
the private setup link printed in that terminal. Stop with Ctrl-C. To keep
the default data in the same place, start subsequent runs from the same
directory. Alternatively, pass an absolute `--data` path on every command.

```sh
umask 077
./drive
```

To add an account, run `./drive invite` in another private
terminal from the same directory.

New data directories are owner-only on Unix. Existing directory permissions
are left in place. During upgrades, stop Drive and back up the data before
replacing the executable. Keep your browser origin unchanged. The bundle
ignores nearby web directories. Use `--web` only to deliberately replace the
entire frontend with a trusted, compatible build.

With the [host prerequisites](#host-prerequisites-and-commands), build one
for the current machine from the repository root with `./drive.sh bundle`.
The output is
`${CARGO_TARGET_DIR:-target}/drive-bundle/drive`. To build a Linux
executable with the Docker builder's CPU architecture and Debian Bookworm
runtime requirements, export the binary stage to a new output directory.

```sh
docker build -f Dockerfile.drive --target binary \
  --build-arg REVISION="$(git describe --always --abbrev=40 --dirty --exclude='*')" \
  --output type=local,dest=./target/drive-linux .
```

Each export also contains `BUILD-INFO.txt` with the source revision and
compiler, and the license terms for the Rust standard library.

On an x86-64 builder, use the optional cross-compilation stage for an ARM64
Linux server. The server uses the same web assets as the native build.

```sh
docker build -f Dockerfile.drive --target arm64-binary \
  --build-arg REVISION="$(git describe --always --abbrev=40 --dirty --exclude='*')" \
  --output type=local,dest=./target/drive-arm64 .
```

### Include the Rust clients

The optional `sync-binaries` target exports three Linux programs together. It builds the same bundled `drive` server, the `fsync` command-line app with browser OIDC sign-in and the independent `fsync-service` automation client. These clients run on the device that holds their keys. Keep their data directories separate from the server volume.

```sh
docker build -f Dockerfile.drive --target sync-binaries \
  --build-arg REVISION="$(git describe --always --abbrev=40 --dirty --exclude='*')" \
  --output type=local,dest=./target/sync-linux .
docker build -f Dockerfile.drive --target arm64-sync-binaries \
  --build-arg REVISION="$(git describe --always --abbrev=40 --dirty --exclude='*')" \
  --output type=local,dest=./target/sync-arm64 .
```

Use the first command for the builder’s architecture. The second cross-compiles the suite for ARM64 on x86-64. For application sign-in, [pair the native CLI](../docs/oidc.md#pair-a-rust-client-with-drive). For unattended transfers, [connect a service](../docs/impl/machines.md#connect-an-automation-client).

The standard Compose image runs the builder's native executable. Use the Docker build
when passing a Linux binary to someone else. Rust diagnostics can include
build paths, and the container builds under `/src` without your home directory.
A browser on a second device still needs HTTPS. See the proxy instructions below.

### Package a Linux demo

To put a Debian build in a tar archive with a quick start, a
[sample music database](../docs/impl/sqlite-example.md), SHA-256 checksums
and third-party notices, run the following from the **same source revision** that
produced the executables. The packager compares it with `BUILD-INFO.txt` and
stops if the revision differs or the sources have local changes. Use Python 3.10
or later and Rust. The packager reads the Cargo dependency
trees and the locally installed browser packages. It may download missing
crates. It takes only the named executables from each output directory and reads the
sample from Git, so local edits to the database stay out of the archive.

```sh
npm ci --prefix drive
python3 scripts/package-drive.py x86_64 target/drive-linux/drive
python3 scripts/package-drive.py aarch64 target/drive-arm64/drive
```

Use the first command after `npm ci` for a native x86-64 Docker build. Only run
the last command if you also built the ARM64 executable. The archives are
`target/drive-linux-x86_64.tar.gz` and `target/drive-linux-aarch64.tar.gz`.

For the three-program exports, use the same prerequisites with `--include-clients`.

```sh
python3 scripts/package-drive.py x86_64 target/sync-linux/drive --include-clients
python3 scripts/package-drive.py aarch64 target/sync-arm64/drive --include-clients
```

The `sync-linux-x86_64.tar.gz` and `sync-linux-aarch64.tar.gz` archives include the two clients, their notices and setup steps.

Unpack into a fresh private directory, change to the extracted folder and run
`sha256sum -c SHA256SUMS`. The checksums catch damage. They do not authenticate
the download. Use a trusted copy.

## Host prerequisites and commands

Use Bash, a native C/C++ build toolchain, Rust via rustup (workspace
minimum 1.90) and Node.js 24 with npm. Rustup installs the release in
[rust-toolchain.toml](../rust-toolchain.toml), which the images and tests
also use. For the browser build, install
**Clang with its WebAssembly backend and `llvm-ar`**. The worker uses
SQLite compiled from bundled C source. Debian packages the tools as
`clang` and `llvm`. Check the compiler and archiver before building.

```sh
clang --print-targets | grep wasm32
llvm-ar --version
```

For versioned tools, export `CC_wasm32_unknown_unknown` and
`AR_wasm32_unknown_unknown` with the matching executable names or paths.
If the default tools are missing and Nix is available, the launcher tries
to build `nixpkgs#llvmPackages.clang-unwrapped` and `nixpkgs#llvmPackages.llvm`
under `$CARGO_TARGET_DIR/drive-tools`. This fallback requires `nix build`
with flake support. Compose installs the tools inside its build stage.

The [launcher](../drive.sh) prefers tools in `~/.cargo/bin`. It adds the
`wasm32-unknown-unknown` target if missing. It installs the Cargo.lock
versions of wasm-bindgen and its test runner under
`$CARGO_TARGET_DIR/drive-tools` if the required executable on PATH doesn't
match. It reuses compatible frontend dependencies and runs `npm ci` when
needed. To build and serve with the defaults, run `./drive.sh`. Use
`./drive.sh --help` to see server options. For a different data directory,
port and quota, run this from the repository root.

```sh
./drive.sh run --data "$HOME/drive-data" --listen 127.0.0.1:9000 --quota 5GiB
```

Issue registration links from another private terminal using the same
data directory and origin.

```sh
./drive.sh invite --data "$HOME/drive-data" --url http://127.0.0.1:9000
```

Use `./drive.sh build` to build the host and browser assets without starting
the server. Keep `drive/dist` in the checkout. To launch the build
directly from the repository root, use `umask 077` then
`"${CARGO_TARGET_DIR:-target}/release/drive"`. The launcher resolves
relative server paths against the repository even when called from elsewhere.
The default data directory is `drive-data`. Use a private directory owned by
the server account. The launcher restricts newly created files and directories
and leaves existing permissions alone. Relative `CARGO_TARGET_DIR` values are
resolved from the invoking directory.

The default quota is 100 GiB of stored ciphertext per account. Quotas do
not reserve free disk space. Monitor the filesystem separately. The Drive
process takes an exclusive lock on the data directory for its lifetime.

## Docker Compose

For a new installation, follow the [PostgreSQL 19 Compose guide](../deploy/compose/README.md). It includes Sync admin, optional OIDC sign-in and commands to back up and restore both stores.

### SQLite alternative

Use Docker with BuildKit and Compose v2. Run from the repository root.
The first build fetches base images, build tools and dependencies. The
runtime image contains the standalone executable. The host needs no
Rust, LLVM or Node.js installation to serve it.

```sh
docker compose -f compose.drive.yaml up --build -d
docker compose -f compose.drive.yaml logs drive
```

When the log says `Drive is listening`, run this in a private terminal
and open the printed link. Repeat for each new account.

```sh
docker compose -f compose.drive.yaml exec drive sh -c 'umask 077; exec drive invite'
```

Compose publishes only `127.0.0.1:8080`. The image disables automatic setup
output and runs as UID/GID 10001. Stop with
`docker compose -f compose.drive.yaml down`. The named volume at
`/app/drive-data` survives container replacement and `down`. Keep the same
Compose project name on subsequent runs to reuse that volume. **Using
`down -v` deletes the data.** For a bind mount, provide an existing
directory owned by 10001 with mode 0700.

To change the host port, use `DRIVE_PORT=9000 docker compose -f compose.drive.yaml up --build -d`.
The container serves on its internal port 8080. Compose sets the origin
for the service and future invite commands together. Keep the same port
setting when recreating the service. An explicit `DRIVE_PUBLIC_URL`
overrides the generated loopback URL.

## HTTPS and other devices

A phone cannot reach the host's loopback address. Give the proxy a hostname
reachable from the phone and a certificate trusted on that device. Use one
HTTPS origin with no path, query or fragment. Replace the example hostname
in the commands and proxy configuration. Keep the service bound to loopback.

```sh
export DRIVE_PUBLIC_URL=https://drive.example.org
docker compose -f compose.drive.yaml up --build -d
docker compose -f compose.drive.yaml exec drive sh -c 'umask 077; exec drive invite'
```

For a native server, export the same variable before `./drive.sh --no-setup`.
After startup, run `./drive.sh invite` in a private terminal. The explicit
`--url` option takes precedence. This Caddyfile assumes a proxy on the same
host with existing certificate files.

```caddyfile
drive.example.org {
    tls /etc/caddy/drive.crt /etc/caddy/drive.key
    reverse_proxy 127.0.0.1:8080
}
```

Preserve the browser Host header, forward WebSocket upgrades and allow the
encrypted upload bodies. Serve Drive at the origin root without rewriting
paths or caching authenticated responses. Restrict the proxy to your own
devices or network while evaluating this prototype.

By default Drive rate-limits the immediate peer. All clients of one proxy
can share a sign-in limit. Set `DRIVE_TRUST_PROXY=true` before starting
Compose or pass `--trust-proxy` to the native server **only** when the
proxy overwrites `X-Forwarded-For` and clients cannot reach the backend
directly. Otherwise leave this setting off.

## Moving to a different origin

Drive warns if it starts with a different public URL on the same data
directory. Browser storage belongs to the old origin, including pending
edits and keys. Change the address deliberately.

1. Sync every browser profile, export any pending work you can and verify that
   each user has the account password and a separate recovery key. Keep a
   stopped backup and a copy of the old address and configuration.
2. Start the server at the new address. Sign in, use the recovery key in
   the first browser and approve the other browsers from there. Check the
   Devices list before removing old enrollments.
3. Issue new share links and invitations with the new address. Revoke
   grants you no longer need. Changing the address does not revoke keys.
4. If you find a browser with edits left behind, keep its site data.
   Temporarily serve the current instance at the old address and use that
   profile to sync or export its files. Never run two servers on the same
   data directory.

## PostgreSQL

See [PostgreSQL 19](../docs/postgresql.md) for connection settings, offline migration and restore checks. The data directory remains required for encrypted objects.

## OpenID Connect

[Set up OIDC sign-in](../docs/oidc.md) with a public or confidential client. Use the exact public origin plus `/drive/oidc/callback` as the redirect URI. Local login remains enabled by default.

## Sync admin

Run `./drive admin-key --out admin-token` in a private directory and set `FSYNC_ADMIN_TOKEN_FILE` to the full path of the new file before starting Drive. Open `/admin/` on the same origin. See [Sync admin](../docs/admin.md) for access control, key rotation, API endpoints and monitoring.

## Backup and restore

1. Let each browser finish syncing. Check **Sync details** and use
   **Export** for blocked changes where offered. Verify those copies and
   keep them private. A server backup cannot capture unsent edits,
   browser-only versions or [offline selections](../docs/impl/offline.md).
   A signed checkpoint still depends on the server's encrypted objects.
2. Stop the server with Ctrl-C or `docker compose -f compose.drive.yaml stop`.
   Copy the **whole** data directory or snapshot the **whole** named volume
   while the service is stopped. Keep the identity database, Sync metadata,
   database journals and encrypted objects from the same instant together.
   With PostgreSQL, also snapshot the database during this same pause.
   Keep the build revision, public URL and deployment configuration alongside
   the backup. Protect the copy like the original.
3. To test recovery, restore to a separate, empty private directory or volume
   and use the matching build. Preserve ownership and permissions. Keep the
   restored instance isolated from devices using the live service. Confirm a
   fresh browser can sign in, recover and download a known file. A client
   that has verified newer state can refuse an older snapshot as a rollback.
4. Restart the original with the same configuration. Keep the recovery key
   and password outside both the drive and the server backup.

## Automated verification

Run these from the repository root. Choose the command for the behavior
you want to check. See the [verification record](../docs/impl/drive-verification.md)
for tested hosts and the [API guide](../docs/impl/api-coverage.md) for the
separate Rust protocol demo.

```sh
./drive.sh test
./drive.sh test-wasm
DRIVE_BROWSER=firefox ./drive.sh test
DRIVE_BROWSER=webkit ./drive.sh test
./drive.sh test-compose
./drive.sh proof
./drive.sh proof-web
./drive.sh storage --shape drive --nodes 1e6 --verify
```

The `test` command builds the standalone executable, runs the Drive host's
Rust tests, runs the portable WebAssembly tests under Node.js and starts
the browser suite against that executable. The `test` and `test-sdk` suites
run the tab handoff tests in Node.js. They need Web Locks, available since
Node.js 24.5. The [version used by CI](.node-version) also works locally.
Use `test-wasm` to run just the portable WebAssembly tests, including
documents and SQLite. Both `test` and `test-wasm` need the
WebAssembly compiler and archiver above. The browser commands use fresh
test accounts and temporary storage. The launcher installs the selected
Playwright browser when needed. Install any required system browser
libraries separately. Set `DRIVE_BROWSER_PATH` to a compatible executable
to skip the download. `CHROMIUM_PATH` also works for
Chromium. Pass Playwright filters after `test` or `test-compose`. For example,
`./drive.sh test tests/sharing.spec.ts tests/sqlite.spec.ts` limits the
browser stage to sharing and database scenarios. The preceding Rust and
Node.js stages still run.

An absolute `DRIVE_SCREENSHOTS` directory enables selected screenshots of
synthetic data. Traces, automatic failure screenshots and video are disabled
because setup links, credentials and keys are private.

`test-compose` needs Docker Compose, Node.js with npm and browser
dependencies. It uses disposable Compose projects and loopback ports.
The HTTPS test adds a test-only Caddy container with a local certificate.
It checks the WebSocket upgrade, replaces the Drive container and verifies
the encrypted edit as the owner and as a fresh link viewer. Cleanup
removes only the test projects and their volumes.

`proof` runs the native checkpoint cases. `proof-web` also needs the browser
prerequisites. It runs a test executable on an ephemeral loopback port with a
new temporary data directory. The test advances the server clock by 91 days
and checks that the original log is empty before recovering in a new browser
profile. Two other cases keep either the local draft or a later version
after a missed upload and verify the selected bytes on a newly paired device.
Use `DRIVE_BROWSER=firefox` or `DRIVE_BROWSER=webkit` to change browsers.
The normal Drive server has no clock control. Neither proof touches a running
Drive or its storage.

The storage command requires the Rust toolchain. Add `--changes 10,100,1000`
to measure how many new pages a second checkpoint needs. This option writes
a temporary encrypted tree and index under `--results` (default
`target/bench-results`). If you interrupt the process, check the printed
scratch path for leftover data. See [checkpoint measurements](../docs/impl/drive-storage.md)
for disk and memory requirements.
