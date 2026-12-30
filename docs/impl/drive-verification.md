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

Run `FSYNC_TEST_PROFILE=plaintext ./drive.sh test` to repeat the browser
tests with a server-readable home space. The default is end-to-end encryption.
Tests that set their own space policy still use that policy.
The image build repeats the sign-up, recovery, library and sharing checks
tagged `@home-profile` with a server-readable home. To limit the browser
tests to that group, run
`FSYNC_TEST_PROFILE=plaintext ./drive.sh test --grep @home-profile`.

On a Mac, [build and test Drive.app](../../macOS/README.md#build-and-test) to check SwiftUI, folder notifications and the packaged helper. On Linux or macOS, `./drive.sh test tests/desktop.spec.ts` exercises the helper with the bundled website and a disposable account.

| Scenario | What the test checks |
| --- | --- |
| [Drive for Mac](../../drive/tests/desktop.spec.ts) | Pair a browser and a native replica, sync both ways, move the mirror, cancel transfers, restore a version and restart an OIDC device offline. Organize files and upload to an online-only folder before keeping it locally. Pair through OIDC with separate Drive and Sync origins and continue uploading during a web rollout. |
| [Recovery](../../drive/tests/recovery.spec.ts) | Each numbered group matches the downloaded file on a narrow screen. The challenge excludes the fixed prefix. |
| [Devices](../../drive/tests/devices.spec.ts) | Pair, revoke, take a stopped-server backup, recover on a fresh profile and check the downloaded bytes. |
| [Transfers](../../drive/tests/transfers.spec.ts) | Check rates and acknowledgements, send small files in a batch, recover a failed ZIP and reconnect after a local outage. |
| [Streaming](../../drive/tests/transfer.spec.ts) | Interrupt a save, verify the previous destination, recover an unread range, compare the saved bytes and test constrained devices and unavailable workers. |
| [Playback](../../drive/tests/playback.spec.ts) | Seek in a video larger than 128 MiB as the owner and a guest. Check the byte ranges, a hard reload, split origins and fallback playback. |
| [PDFs](../../drive/tests/pdf.spec.ts) | Search, rotate a page, select text, recover a short read and keep large files out of the whole-file path. |
| [Tables](../../drive/tests/csv.spec.ts) and [text](../../drive/tests/reader.spec.ts) | Round-trip quoted cells and Markdown with line endings intact. Interrupt the Markdown worker and recover the same source after a slow restart. Preserve JSON numbers and duplicate keys. Check that untrusted HTML stays inert. |
| [Archives](../../drive/tests/archives.spec.ts) and [books](../../drive/tests/books.spec.ts) | Extract a single ZIP entry, read a comic or embedded Apple preview and navigate EPUB chapters without fetching third-party resources. |
| [Trash](../../drive/tests/trash.spec.ts) | Check quota recovery, nested items, cancellation, stale confirmations and access to shared spaces after removal. |
| [Filesystem libraries](../../drive/tests/filesystem.spec.ts) | On Linux, edit ordinary files from Drive and outside it. Exercise concurrent changes, interrupted transfers, restore, permanent deletion and the admin view. |
| [Folder listings](../../drive/tests/folder-refresh.spec.ts) | Refresh immediately when idle and coalesce changes during a slow listing. |
| [Shared tabs](../../drive/tests/tabs.spec.ts) | Close the original tab during an upload, refresh two tabs, verify changes offline and isolate download progress. |
| [Updates across tabs](../../drive/tests/release-tabs.spec.ts) | Reload one tab first, join from a fresh tab, verify the original deadline and check cancellation, timeout and sign-out. |
| [Reload](../../drive/tests/refresh.spec.ts) | Reopen a pending upload across refresh and check that the one-use handoff expires. |
| [Office](../../drive/tests/office.spec.ts) | Start editing before installation, keep unsaved changes and the edit lock, reopen saved files and verify Writer, Calc and Impress. |
| [Document imports](../../drive/tests/imports.spec.ts) | Make editable copies of older Office documents while retaining the original bytes. Distinguish templates from source files with the same extension. |
| [Office hosting](../../drive/tests/office-host.spec.ts) | Check the isolated renderer, optional mirror and disabled or manual installation policies. |
| [Concurrent edits](../../drive/tests/documents.spec.ts) | Edit offline on two devices, reconnect, merge and compare. |
| [Sharing](../../drive/tests/sharing.spec.ts) | Isolate shared folders, invite a writer, verify selection direction and remove access. |
| [SQLite](../../drive/tests/sqlite.spec.ts) | Reconcile competing changes, resolve hidden rows, test migrations and recover pending writes. |
| [Service accounts](../../drive/tests/machines.spec.ts) | Limit delegated access to a folder and test revocation. |
| [Automation client](../../drive/tests/service-client.spec.ts) | Register a native service, verify upload limits and read access, remove grants and revoke access after restart. |
| [Sync admin](../../drive/tests/admin.spec.ts) | Exercise separate operator sessions, account and namespace views, invitations, quotas, device holds and audit events. |
| [OpenID Connect](../../drive/tests/oidc.spec.ts) | Use a local test issuer to exercise provider login, recovery, renewal, invitation acceptance and trusted native clients. |
| [Operator OIDC](../../drive/tests/admin-oidc.spec.ts) | Check separate issuers and callbacks, key fallback, signed group and subject policy, replay rejection and operator attribution. The [optional Dex test](../../drive/tests/compose-dex.smoke.ts) uses real Compose services. |
| [Native OIDC apps](../../drive/tests/native-app.ts) | Enroll two CLI clients through browser sign-in, approve their separate keys, compare downloaded bytes and verify all three app namespaces in Sync admin. |
| [Migration](../../drive/tests/postgres.spec.ts) | Copy metadata to PostgreSQL, recover from a new browser, and reject an unrelated object volume. |

### Optional browser checks

- Set `DRIVE_TEST_PREVIOUS_WEB` to a bundle that writes version 1 blob records to test pending uploads across a storage upgrade. Set `DRIVE_TEST_DEPLOYED_WEB` to a build that already writes version 2 records to test a UI upgrade with the same storage format. For the reverse direction, set `DRIVE_TEST_ROLLBACK_WEB` to a compatible fallback bundle. The [refresh tests](../../drive/tests/refresh.spec.ts) stage unsent data, replace the UI on the same origin and verify the finished file on a second device. Use `DRIVE_TEST_LEGACY_WEB` for a browser with a password-protected OIDC replica.
- The image workflow checks staggered tab updates against the combined executable. For a split OIDC rehearsal, point `DRIVE_TEST_DEPLOYED_WEB` at the previous Drive assets with a different worker URL and set `DRIVE_WEB_BIN` to the static server. The test stops Sync, queues a file, updates two tabs and saves another file in the third. After Sync restarts, all three tabs must share a single writer and provider exchange. A separate browser verifies the queued file byte for byte.
- Two tests also exercise a server outage with an upload visible in two tabs and a tree upgrade on a second device while the first has a pending file. They use `DRIVE_TEST_ROLLBACK_WEB` or, if unset, `DRIVE_TEST_PREVIOUS_WEB`. Without either setting, they run across a restart of the current release. Only the first test needs a browser with shared workers. For the [tree upgrade](../../drive/tests/trash.spec.ts), use the pre-tree-v2 Drive assets pinned by [the image checks](../../deploy/images/test-upgrade.sh). A recent fallback that already supports tree v2 can finish both uploads instead of leaving two drafts to export.
- For [full Office coverage](office.md#limits-and-verification), set `DRIVE_TEST_OFFICE_DIR` to a verified local mirror and run Chromium with WebGL in workers. Set `DRIVE_TEST_OFFICE_CDN=1` to test direct vendor downloads. The combined and split deployments each download a full suite into a fresh Chromium profile. The [split test](../../drive/tests/origins.spec.ts) starts typing during installation, switches to Writer and verifies the saved text after a reload without fetching the components again.
- Set `DRIVE_TEST_SOFFICE` to the path of the LibreOffice executable alongside `DRIVE_TEST_OFFICE_DIR` to generate the full set of import fixtures. Without the executable or a prepared `DRIVE_TEST_IMPORT_DIR`, the conversion test uses a single RTF file.
- For playback, install FFmpeg with libvpx and libx264. Codec support also depends on the browser. Set `DRIVE_TEST_WEBM` to the absolute path of a disposable seekable WebM larger than 128 MiB to use it for both encrypted and Linux filesystem playback. Set `DRIVE_TEST_MEDIA_PAUSE_MS=180000` to seek after a three-minute pause.
- On Linux, set `DRIVE_TEST_HANDOVER=1` to include a bandwidth drop during a native library upload and download. This adds several minutes.
- Run the [transfer benchmarks](drive-transfers.md) separately to compare the time until the name appears, the local save, peer visibility and a verified cold download.

### Check for paused spaces across a client upgrade

The [version-change test](../../drive/tests/version-change.spec.ts) checks
two idle tabs and a third tab with an offline draft. All three must notice
a signed policy change, including when the outbox is empty. The test exports
the draft, cancels the reload and checks that the same bytes can still be
exported. It then confirms the reload and compares the synced file on a
different device. It needs shared workers. Use a browser with the Navigation
API to check that each click shows just one prompt. Older WebKit versions
may also show their own warning before leaving the page.

The [service check](../../drive/tests/service-client.spec.ts)
also exercises an older unattended client. It must identify the paused grant,
refuse to list stale files and recover with the same private replica.

Use a disposable copy of the current UI with its supported tree version
limited to 1. This lets an ordinary **Empty trash** operation on the current
client exercise the update warning on the other devices. An actual old
release may predate the warning. Run these commands from the repository
root at the revision under test. Never deploy the test bundle.

```sh
(
  set -eu
  fixture=$(mktemp -d)
  trap 'rm -rf -- "$fixture"' EXIT
  git archive HEAD Cargo.toml Cargo.lock LICENSE.md crates drive drive.sh | tar -xf - -C "$fixture"
  (
    cd "$fixture"
    python3 - <<'PY'
from pathlib import Path
source = Path("crates/fsync-client/src/log/apply.rs")
text = source.read_text()
version = "pub(crate) const ENGINE_VERSION: u32 = fsync_tree::ENGINE_VERSION;"
assert text.count(version) == 1
source.write_text(text.replace(version, "pub(crate) const ENGINE_VERSION: u32 = 1;"))
PY
    CARGO_TARGET_DIR="$fixture/target" ./drive.sh build-web
    CARGO_TARGET_DIR="$fixture/target" cargo build --locked -p fsync-client-native --bin fsync-service
  )
  export DRIVE_TEST_OLDER_READER="$fixture/drive/dist"
  export DRIVE_TEST_OLDER_SERVICE="$fixture/target/debug/fsync-service"
  ./drive.sh test tests/version-change.spec.ts tests/service-client.spec.ts
)
```

## Exercise PostgreSQL

By default the browser suite runs on SQLite and skips the PostgreSQL migration.
To include it and run the admin, provider and multi-app scenarios against PostgreSQL,
create **four separate empty disposable databases**. Give the test role
permission to create tables in each. Put each connection URL in its own
private file, using [the server connection settings](../postgresql.md).
Use absolute paths. The browser fixtures remove their temporary directories
and leave the databases populated. Discard the databases after the run.
For a private PostgreSQL CA, also set `DRIVE_TEST_DATABASE_CA_FILE` to
the absolute path of the test cluster’s CA certificate.

```sh
DRIVE_TEST_MIGRATION_URL_FILE="$HOME/test-db/migration" \
DRIVE_TEST_ADMIN_URL_FILE="$HOME/test-db/admin" \
DRIVE_TEST_OIDC_URL_FILE="$HOME/test-db/oidc" \
DRIVE_TEST_NATIVE_URL_FILE="$HOME/test-db/native" \
./drive.sh test tests/postgres.spec.ts tests/admin.spec.ts tests/oidc.spec.ts
```

To exercise Mac and browser interoperability on PostgreSQL, use three separate
empty databases with the same setup. Each scenario uses SQLite when its
variable is unset. The separate-origin test always uses its own SQLite instance.

```sh
DRIVE_TEST_MAC_PAIR_URL_FILE="$HOME/test-db/mac-pair" \
DRIVE_TEST_MAC_OIDC_URL_FILE="$HOME/test-db/mac-oidc" \
DRIVE_TEST_MAC_FILES_URL_FILE="$HOME/test-db/mac-files" \
./drive.sh test tests/desktop.spec.ts
```

## Self-hosted deployments

| Check | What it does |
| --- | --- |
| `./drive.sh test-compose` | Replaces containers over loopback HTTP and proxied HTTPS. Tests PostgreSQL 19, operator key rotation and recovery from a paired backup in a fresh project. |
| [Prebuilt Compose tests](../../deploy/compose/README.md#rehearse-recovery-and-replica-handoff) | Reuse the three runtime images. Exercise split origins, TLS object storage, one to three API replicas, leader replacement and recovery into a fresh browser. |
| [FoundationDB recovery](../foundationdb.md#back-up-and-recover) | Check writes through a process failure and full restart. Restore the database and its objects together in isolation. |
| [`deploy/helm/check.sh`](../../deploy/helm/check.sh) | Lints the chart and checks valid and invalid configurations offline. |
| `DRIVE_TEST_KIND_CONTEXT=kind-my-cluster ./drive.sh test-helm` | Starts a three-instance PostgreSQL 19 cluster, checks the operator’s live database and TLS readings, replaces the primary, writes again, restores to another release and verifies downloaded bytes. |

Follow the [kind setup instructions](../../charts/sync/README.md#reproduce-the-checks)
before the Helm test. Use a disposable cluster. The
[hosting walkthrough](../../drive/demo/README.md#record-the-self-hosting-walkthrough)
adds an end-to-end sign-in through Dex and exercises the command-line service
client against Compose.

## Portability

Run [`scripts/portable-check.sh`](../../scripts/portable-check.sh) for the native
and mobile target checks. See [portability](portability.md) for the distinction
between running a client and type-checking its target.

A release build should be exercised on the target platform, including a
restore into a clean data directory. Verify the checksums inside the archive
with `sha256sum -c SHA256SUMS` before running its executable.
