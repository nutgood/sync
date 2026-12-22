# Measure Drive startup

The [startup proof](../../drive/tests/startup.proof.ts) measures the first
interactive form, deferred Rust worker, signed-in file view and static asset
transfer. It also checks that a pinned file remains readable offline.

## Standalone build on 2026-12-22

The [x86-64 package](drive-verification.md) and Chromium 161.0.8219.4
ran on the same Linux machine. These are five-trial medians on loopback.
Remote latency, download speed and the client CPU can change the result.

| Profile | FCP ms | Form ms | Worker ms | Auth ms | Unlock ms | Active ms | Wall ms | Static bytes downloaded |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Setup | 60.0 | 33.9 | 42.1 | 264.8 | 81.7 | 379.6 | 529.1 | 3,407,684 |
| Recover | 60.0 | 36.3 | 41.5 | 230.3 | 115.3 | 381.8 | 486.4 | 3,407,684 |
| Warm | 56.0 | 30.0 | 38.3 | 233.2 | 0 | 267.3 | 307.8 | 592 |
| Cleared | 60.0 | 33.9 | 42.7 | 247.3 | 0 | 281.2 | 321.7 | 3,407,684 |

A new browser downloaded 590,882 bytes before password submission. The
worker and its Rust and SQLite WebAssembly module added 2,816,802 bytes
after submission. The module alone accounted for 2,807,899 bytes with
Brotli. The complete set of assets totaled 4,326,219 bytes with gzip
fallback and 11,508,446 bytes with identity encoding. A warm sign-in
reused eight cached assets and fetched only the 592-byte HTML document.
All five trials ended with a successful offline file comparison.

## Run it

Use a Drive build with **Make available offline**, the repository's installed
Playwright dependencies and Chromium. From the workspace root, measure the standalone executable created
by `./drive.sh bundle` with the default target directory.

```sh
export DRIVE_BIN="$PWD/target/drive-bundle/drive"
cd drive
DRIVE_TEST_BUNDLE=1 DRIVE_BROWSER=chromium \
  ./node_modules/.bin/playwright test --config=playwright.startup.ts
```

Set `DRIVE_BROWSER_PATH` to the absolute path of a system Chromium executable
when needed. To measure a development build instead, start from the workspace
root and use the existing `drive/dist` with an explicit web directory.

```sh
export DRIVE_BIN="$PWD/target/release/drive"
cd drive
DRIVE_TEST_BUNDLE=0 DRIVE_BROWSER=chromium \
  ./node_modules/.bin/playwright test --config=playwright.startup.ts
```

Adjust `DRIVE_BIN` for a custom target directory. The proof builds nothing.
Keep the executable and web assets unchanged during the run. Use the same
browser version, host and load conditions when comparing builds.

## What runs

Each of five trials starts a temporary loopback host and two fresh browser
contexts. One Chromium process handles all trials at a 1440 × 920 viewport.
The proof uses the normal app and account flows. It records no screenshots,
video or traces. Keep Playwright debug logging and recording disabled during
credential entry.

| Profile | What the browser does |
| --- | --- |
| `setup` | Creates a new account, saves and confirms the recovery key, and reaches a writable empty drive. A small text file is uploaded and synced after timing ends. |
| `recover` | Opens a clean profile, signs in and completes device recovery. The timer waits for the actual file and enabled upload controls. The file is then pinned. |
| `warm` | Signs in again from a new tab of the enrolled profile, retaining its HTTP cache and local replica. |
| `cleared` | Repeats sign-in after Chromium clears the HTTP cache. IndexedDB and the enrolled device remain intact. |

After the last timed visit, the proof disables networking and verifies the
downloaded file byte for byte. Initial authentication still requires the
server. The test demonstrates offline file access after login.

## Read the timing table

The table reports medians in milliseconds. Each column is computed separately.

- **FCP** is Chromium's first contentful paint. **Form** is the first animation
  frame with the password field laid out, which can precede the recorded paint.
- **Worker** runs from password submission to the worker's first configuration
  fetch after Wasm initialization. It includes loading, initialization and
  scheduling. **Auth** already includes this interval and ends at the key
  prompt or, on an enrolled device, at the writable file view.
- **Unlock** runs from submitting the key confirmation or recovery form to the
  writable view. It is zero for enrolled sign-ins.
- **Active** adds Form, Auth and Unlock per trial, excluding scripted typing
  and key handling. **Wall** measures navigation to the writable view including
  those steps. Neither includes browser process startup or server launch.

## Read the byte table

**Wire B** sums public static response bodies observed by the document and
dedicated worker. The proof uses Resource Timing's `encodedBodySize` on a
network transfer and counts zero bytes when `transferSize` indicates a cache
hit. HTTP headers, transport overhead, account calls, sync traffic and file
payloads are excluded.

The per-asset table compares fresh sign-in (**Cold**) and enrolled reuse
(**Warm**). `form` and `auth` separate requests started before and after
password submission. `id` means identity encoding. **Raw** counts each asset
once without HTTP compression. Fonts and images retain their own file formats.

After timing, separate loopback requests ask for identity, Brotli and gzip.
The proof decompresses each available variant and compares it to the original
bytes. A dash means the host served identity for that request. The totals
include identity fallback. These are assets used through the first file view.
Features loaded later can transfer additional bytes.
