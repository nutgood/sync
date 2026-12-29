# Client portability

See [the transfer guide](transfers.md) for the standalone browser package,
the native adapter and the default behavior of custom hosts.

The same [Rust client](../../crates/fsync-client/src/lib.rs) runs on the
native test host and in Drive's browser worker. The ARM64 Android and iOS
checks cover Rust types, including the optional SQLite SDK. Shipping a
native phone app still requires platform builds, integration and device tests.

## What ran

Checked on 2026-12-22 from x86-64 NixOS with Rust 1.100.1. The workspace
declares Rust 1.90 as its minimum. The [verified build](drive-verification.md)
passed 65 native adapter tests and 43 native SQLite tests. One additional
adapter entry is a helper launched by the crash test. All 60 Wasm tests
passed, including 37 SQLite cases.

| Target | Evidence | Boundary |
| --- | --- | --- |
| `x86_64-unknown-linux-gnu` | Workspace check across all Cargo targets. Native file store, HTTP, WebSocket and SQLite library tests. The [protocol demo](api-coverage.md) exercises the server and SDK together. | A host check alone skips the browser adapter's Wasm-only code. |
| `wasm32-unknown-unknown` | Built the actual [web adapter](../../crates/fsync-web/src/host.rs) with bundled SQLite. Generated browser glue and validated its Wasm module. Executed Wasm library tests in Node.js. | Node exercises the SDK. [Browser tests](../../drive/tests/) cover the Svelte interface, worker, locks, IndexedDB and host integration separately. |
| `aarch64-linux-android` | Rust type checks passed for the client, documents and SQLite SDK. | Android NDK and device execution unavailable here. |
| `aarch64-apple-ios` | The same Rust type checks passed for the iOS device target. | Xcode, the iOS SDK, a simulator and device execution unavailable here. |
| Other native targets | No checks in this run. | No Windows, macOS or physical ARM host result is implied. [Linux ARM64 server checks](drive-verification.md) used emulation. |

The portable client depends on the crypto, protocol, chunk, Prolly tree,
file tree and document crates. Its normal dependency graph excludes Tokio,
reqwest and SQLite on all four targets above. [SQLite](sqlite-example.md)
is a separate client library that builds an in-memory SQL database from
replicated logical changes. Its [Cargo features](../../crates/fsync-sqlite/Cargo.toml)
select bundled SQLite on native hosts and `sqlite-wasm-rs` for the browser.
The server's own SQLite storage is independent of that client feature.

### SQL functions in a shared schema

The two bundled SQLite builds have different versions and compile options.
Native hosts use 3.55.0 and browsers 3.54.1 with the locked dependencies.
Every device compiles the same schema, so the SDK
[adds the functions](../../crates/fsync-sqlite/src/functions.rs) that one
build lacks. Constraints, indexes, generated columns, views and triggers
can use the following on every target, in addition to SQLite's core, date,
JSON, aggregate and window functions.

- `soundex`. The native build includes it. The SDK supplies it in browsers.
- `acos`, `acosh`, `asin`, `asinh`, `atan`, `atan2`, `atanh`, `ceil`,
  `ceiling`, `cos`, `cosh`, `degrees`, `exp`, `floor`, `ln`, `log`,
  `log10`, `log2`, `mod`, `pi`, `pow`, `power`, `radians`, `sin`, `sinh`,
  `sqrt`, `tan`, `tanh` and `trunc`. The browser build includes them. The
  SDK supplies them on native hosts.

Rounding, `sqrt` and `mod` are exact. The last digit of the others, such
as `sin` or `pow`, depends on the platform's math library. Avoid comparing
their results for equality in a constraint or a unique index, since devices
could then disagree on which rows are valid. Generated columns are computed
on each device and never transmitted.

An exported file keeps its schema text. Another SQLite tool needs the same
functions to write to it.

The SDK replaces `log` with two arguments on every target, because SQLite
3.55 changed it. The base must be above one. Other built-in functions and
conversions keep the behavior of their SQLite version.

| Expression | Native 3.55.0 | Browser 3.54.1 |
| --- | --- | --- |
| `substr(x'',1)` | Empty BLOB | `NULL` |
| `CAST('Inf' AS REAL)`, also in arithmetic | Infinity | `0.0` |
| `round(0.49999999999999994)` | `0.0` | `1.0` |
| `printf('%.2g',26500.0)` | `2.7e+04` | `2.6e+04` |
| `date('2023-02-31','start of day')` | `2023-03-03` | `2023-02-31` |
| `date('2024-01-31','+1 month','weekday 0','floor')` | `2024-03-03` | `2024-03-01` |
| `datetime('2024-01-01','+24:00')` | `2024-01-02 00:00:00` | `2024-01-01 00:00:00` |
| `strftime('%Y','-0100-01-01')` | `-0100` | `-100` |

These come from comparing the two sources and are not a complete list.
The `printf` row stands for `%e` and `%g` when the first digit they drop is a
five. Fixed notation such as `%.2f` gave equal results in a comparison of
over 80,000 amounts, most of them at or next to a half.

In a constraint or generated column, such a difference can hide a row on
one platform only. Test for an empty BLOB with `length`, and reject text
such as `'Inf'` before converting it. Accept a date only if
`date(d) IS d`, before applying modifiers to it. Replicated values do not
differ. Every device loads the same numbers, including infinity.

Run the [function tests](../../crates/fsync-sqlite/src/functions.rs)
on both targets when updating `rusqlite` or `sqlite-wasm-rs`. Setting
`SQLITE_WASM_RS_SOURCE_DIR` to the native 3.55.0 source does not link with
`sqlite-wasm-rs` 0.7.0, whose C library lacks `__signbitl`. Prefer a release
that bundles the same SQLite version as `libsqlite3-sys`.

## Repeat the native and web checks

From the repository root, use a host C/C++ toolchain for the native build.
Cargo's `--all-targets` selects libraries, binaries, tests and examples for
the current platform. Cross-compiling needs a separate `--target`.

```sh
cargo check --locked --workspace --all-targets
cargo test --locked --lib -p fsync-client-native -p fsync-sqlite
cargo run --quiet --locked -p fsync-e2e --example protocol
```

The browser build here used Clang and llvm-ar 21.1.8, Node.js 24.22.3,
and wasm-bindgen CLI and test runner 0.2.130 matching the lockfile. Clang
needs its `wasm32` backend for the bundled SQLite C source. The following
commands assume the tools and Rust target are already installed. They leave
the generated development files under the Cargo target directory.

```sh
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target/portable-checks}"
cargo build --locked --target wasm32-unknown-unknown -p fsync-web
wasm-bindgen --target web --out-name sync --out-dir "$CARGO_TARGET_DIR/web" \
  "$CARGO_TARGET_DIR/wasm32-unknown-unknown/debug/fsync_web.wasm"
node -e 'new WebAssembly.Module(require("node:fs").readFileSync(process.argv[1]))' \
  "$CARGO_TARGET_DIR/web/sync_bg.wasm"
CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
  cargo test --locked --target wasm32-unknown-unknown \
  -p fsync-client -p fsync-document -p fsync-sqlite \
  -p fsync-prolly -p fsync-tree -p fsync-playground
```

[Drive's launcher](../../drive.sh) also provides `./drive.sh test-wasm`,
which can obtain missing tools. `./drive.sh test` builds and tests the web app.
A phone-sized browser viewport checks layout. It cannot establish native app
support, OS background behavior or physical device resource limits.

## ARM64 checks without phone SDKs

With the Rust targets installed and dependencies cached, run the optional
[check script](../../scripts/portable-check.sh). It uses `cargo check --frozen`
and scopes both SQLite settings to each check.

```sh
rustup target list --installed
./scripts/portable-check.sh
# Or check just one target
./scripts/portable-check.sh aarch64-linux-android
./scripts/portable-check.sh aarch64-apple-ios
```

Two changes to the build apply only to those Rust checks.

- The [`blake3-pure` feature](decisions/crypto.md#implementation-note-crypto-3-fsync-crypto-mobile-target-checks)
  bypasses the ARM C implementation. Without it the default core check stopped
  at `aarch64-linux-android-clang` on Android and `xcrun` on iOS.
- The bundled SQLite C build also requires those tools. With the locked
  `libsqlite3-sys` 0.41.0, `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` selects external
  linking. `SQLITE3_NO_PKG_CONFIG=1` disables probing the build host. The
  build script uses its shipped Rust declarations and requests `-lsqlite3`.
  Cargo checks the Rust calls without compiling SQLite, resolving symbols
  or verifying any SQLite library on the phone. Keep these settings out of
  application and release builds.

## What a mobile integration still needs

On an Android build host configure the NDK's target Clang and llvm-ar for
the app's API level. On macOS use Xcode with the matching iOS SDK. With the
standard features and the corresponding toolchain, build the libraries for
the selected target. These are follow-up commands for an SDK-equipped host.

```sh
cargo build --locked --target aarch64-linux-android -p fsync-client -p fsync-sqlite
cargo build --locked --target aarch64-apple-ios -p fsync-client -p fsync-sqlite
```

A library build still leaves the application link and host integration.
The [host traits](../../crates/fsync-client/src/host.rs) require an HTTP
transport, a clock, durable atomic local storage and, for user accounts,
an identity token source. WebSockets enable live editing. Hosts without
realtime can use polling. Drive supplies these through a [worker](../../drive/src/worker.ts).
The [native adapter](../../crates/fsync-client-native/src/lib.rs) provides
a Tokio runner, HTTP, WebSockets and file storage on Linux. This check did
not build that adapter for a phone.

Keep the single-threaded client on a local executor. Drive its sync loop
while active and resume durable work after suspension. Test storage and
key protection, account recovery, offline writes across process death,
reconnection and SQLite import/export on each intended device. Native
Swift, Kotlin and desktop language bindings are outside this PoC.
