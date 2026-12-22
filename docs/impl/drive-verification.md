# Verify Drive

The tests run against fresh data directories and disposable browser profiles.
Do not use a production account or data directory. Start from the repository
root with the [build prerequisites](../../drive/INSTALL.md#host-prerequisites-and-commands).

## Native and browser clients

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
./drive.sh test
```

The last command builds the Svelte client, the Rust WebAssembly worker and
the bundled host. It runs the portable tests in Node, then launches Playwright.
Set `DRIVE_BROWSER=firefox` or `DRIVE_BROWSER=webkit` to exercise other engines.
WebKit needs an active network interface even when all traffic stays on loopback.

| Scenario | What the test checks |
| --- | --- |
| [Recovery](../../drive/tests/recovery.spec.ts) | Each numbered group matches the downloaded file on a narrow screen. The challenge excludes the fixed prefix. |
| [Devices](../../drive/tests/devices.spec.ts) | Pair, revoke, take a stopped-server backup, recover on a fresh profile and check the downloaded bytes. |
| [Transfers](../../drive/tests/transfers.spec.ts) | Download encrypted chunks, check the recent rate, go offline, queue a change and resume. |
| [Concurrent edits](../../drive/tests/documents.spec.ts) | Edit offline on two devices, reconnect, merge and compare. |
| [Sharing](../../drive/tests/sharing.spec.ts) | Isolate shared folders, invite a writer, verify selection direction and remove access. |
| [SQLite](../../drive/tests/sqlite.spec.ts) | Reconcile competing changes, resolve hidden rows, test migrations and recover pending writes. |
| [Service accounts](../../drive/tests/machines.spec.ts) | Limit delegated access to a folder and test revocation. |
| [Automation client](../../drive/tests/service-client.spec.ts) | Register a native service, verify upload limits and read access, remove grants and revoke access after restart. |

## Deployment and portability

Run `./drive.sh test-compose` with Docker Compose to exercise a fresh volume
and container replacement over HTTP and proxied HTTPS. Run
[`scripts/portable-check.sh`](../../scripts/portable-check.sh) for the native
and mobile target checks. See [portability](portability.md) for the distinction
between running a client and type-checking its target.

A release build should be exercised on the target platform, including a
restore into a clean data directory. Verify the checksums inside the archive
with `sha256sum -c SHA256SUMS` before running its executable.
