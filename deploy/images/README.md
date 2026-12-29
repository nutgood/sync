# Container images

The [image workflow](../../.github/workflows/images.yml) builds Linux amd64 and arm64 on native runners. It runs [smoke tests](check.sh) against the actual non-root, read-only runtime images. A pull request can build and test. Only main and version tags can publish from the repository. The publishing job imports the exact tested images, creates registry indexes, verifies both platforms and runs the pulled amd64 images. It [moves the public tags](promote.sh) after attesting every image.

The image checks cover the Drive media worker, Office routes and the separation of API, web and admin assets. Publication also requires the Rust workspace tests, the [live PostgreSQL tests](../../scripts/test-postgres.py), the [PostgreSQL recovery drills](../../scripts/test-postgres-failover.py), [FoundationDB conformance and recovery](../../scripts/test-foundationdb-failover.py) and deployment checks. A separate job runs the WebAssembly tests, builds the SDK package and runs the complete browser suite against the programs from the amd64 images. The amd64 job runs [browser tests](../compose/README.md#rehearse-recovery-and-replica-handoff) on the built images before exporting them. Those tests restore a matched backup and replace the elected worker in a three-API installation.

| Image | Port | Contents |
| --- | --- | --- |
| `ghcr.io/nutgood/sync` | 8080 | Sync API and operator console |
| `ghcr.io/nutgood/drive` | 8081 | Static Svelte / WebAssembly app, with the API origin supplied at startup |
| `ghcr.io/nutgood/sync-host` | 8080 | Combined server for a single origin |

Main builds publish `main`, `latest` and `sha-<40-character-commit>`. Version tags add their own tag. An index digest works for both architectures.

The `main` and `latest` tags only move to newer commits. Repeating a job for an older commit publishes its `sha-` tag and leaves the others in place. The `build-<run>-<attempt>` tags hold uploads that a job has yet to check and attest. Don't deploy them.

Each image lists its dependencies and their terms in `/app/THIRD-PARTY.txt`, with the Rust standard library in `/app/RUST-LIBRARY.html`. The FoundationDB client license is in `/usr/share/doc/foundationdb/LICENSE`.

## Pin verified images

Choose a trusted full commit SHA and its successful [image run](https://github.com/nutgood/sync/actions/workflows/images.yml). From the matching source checkout, use Bash and an authenticated [GitHub CLI](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations) with registry read access. Set `RUN_ID` and `COMMIT` independently of the downloaded file. Keep one directory per release outside the checkout.

```sh
set -eu
release="$HOME/sync-releases/${RUN_ID:?set RUN_ID}"
mkdir -p "$release"
gh run download "$RUN_ID" -R nutgood/sync -n release-manifest -D "$release"
deploy/images/pin.sh compose "${COMMIT:?set COMMIT}" "$release/images.txt" > "$release/images.env.new"
mv "$release/images.env.new" "$release/images.env"
```

[The helper](pin.sh) verifies the manifest and all three image attestations against the repository, workflow and source revision. It prints settings only after every check passes. It does not pull the image layers or change a running deployment. You can also supply a versioned release's `images.txt`.

For [Compose](../compose/README.md), use both environment files on every command. Omit `--env-file .env` when using defaults. Keep any additional `-f` options for your profile. Exported shell variables override env files, so clear stale image settings before checking the resolved images.

```sh
unset SYNC_IMAGE SYNC_API_IMAGE DRIVE_WEB_IMAGE
docker compose --env-file .env --env-file "$release/images.env" config --images
```

The combined stack uses `SYNC_IMAGE`. [Separate origins](../../docs/browser-apps.md) use `SYNC_API_IMAGE` and `DRIVE_WEB_IMAGE`. After the [upgrade checks](../compose/README.md#upgrade-an-existing-deployment), pull the selected images and use `up -d --wait --no-build`.

For [Helm](../../charts/sync/README.md#separate-drive-and-sync), choose `helm-split` for separate origins or `helm-combined` for a single origin. The overlay sets image digests and `web.enabled`. Supply it last on every render and upgrade, together with your normal values.

```sh
deploy/images/pin.sh helm-split "$COMMIT" "$release/images.txt" > "$release/images.yaml.new" &&
  mv "$release/images.yaml.new" "$release/images.yaml"
helm template team charts/sync -f your-values.yaml -f "$release/images.yaml"
```

Retain the old pins, configuration and matching database and object backup. A schema change can require a [coordinated stop and restore](../../docs/postgresql.md#upgrade-an-existing-postgresql-deployment) for rollback. Keep API, browser and operator origins stable.

## Portable releases

[Versioned releases](https://github.com/nutgood/sync/releases) include `SHA256SUMS`, `images.txt` and one Docker archive per image and platform. For a private mirror or a machine without registry access, download the checksums and the required archives. This example installs the two split images on Linux amd64. Substitute `arm64` on ARM servers.

```sh
set -eu
for archive in sync-amd64.tar.gz drive-amd64.tar.gz; do
  gh attestation verify "$archive" --repo nutgood/sync
  grep -F "  $archive" SHA256SUMS | sha256sum --strict -c -
  docker load -i "$archive"
done
export SYNC_API_IMAGE=sync-ci/sync:amd64 DRIVE_WEB_IMAGE=sync-ci/drive:amd64
docker compose -f compose.yaml -f deploy/compose/split.yaml up -d --no-build --wait
```

Verify downloads on a connected machine before transferring them to an offline network. Imported Docker tags are local to that engine. Import the images on every node or push them to a trusted registry and use the mirror's digests. PostgreSQL and the Kubernetes operator use their own published images.

## Release a version

Set the same version in the workspace `Cargo.toml`, both npm packages,
the npm lockfile and `appVersion` in [the Helm chart](../../charts/sync/Chart.yaml).
Use only the three numbers for the Apple apps. For instance, `1.2.3-rc.1`
uses `1.2.3` on iOS and macOS.

From a full checkout, run [the version check](../../scripts/check-versions.py)
with `--tag v<version>` and run [the old SDK check](../../scripts/test-storage-compat.sh).
Then tag that commit `v<version>`. Once the release exists, use a new version
for changes so the image tags keep matching the published archives.

## Update the base images

[Dockerfile.drive](../../Dockerfile.drive) pins its base images by digest, so both architectures and every rebuild start from the same files. Refresh the multi-platform digests when updating the base images to pick up Debian fixes. Check that each index includes Linux builds for both amd64 and arm64. To move to a new Rust release, change the image and `rust-toolchain.toml` together.

## Reproduce the build

Run from the repository root with Bash, Docker Buildx, curl and gzip. No registry credentials are required to build locally.

The build downloads the FoundationDB client for the target architecture.
It uses a [local copy](foundationdb-7.4.8.LICENSE) of the
[upstream license](https://github.com/apple/foundationdb/blob/7.4.8/LICENSE).
When updating the client, copy the license from the same release and update
the file name and checksums in the build.

```sh
REVISION=$(git rev-parse HEAD) docker buildx bake -f deploy/images/docker-bake.hcl --load
deploy/images/check.sh
deploy/images/export.sh "$(docker image inspect --format '{{.Architecture}}' sync-ci/sync:local)" dist
```

To repeat the browser checks on a Linux amd64 host with Node 24 and Docker
Buildx, use the
following commands after building the images. The test extracts the previous
Drive static files by image digest. For an offline run, set
`DRIVE_TEST_ROLLBACK_WEB` to an absolute path containing the verified
9f555ee Drive assets. The test also exports the local `proof-binary`
target to exercise retention after 91 simulated days. It checks the
server revision before and after retrying an unconfirmed upload in both
browser versions. It also recovers two edits to the same file, selects
each version in separate runs, and compares the downloaded bytes on a
fresh device. The temporary host runs only during tests. The rollback
test uses a space on tree engine 1.
After an owner enables tree engine 2, every client needs to support it.

The [tab update checks](../../drive/tests/release-tabs.spec.ts) use the
combined image and change the worker URL between page loads. They cover a
staggered reload, closing the last old tab, cancellation, expiry and sign-out.

```sh
(cd drive && npm ci && ./node_modules/.bin/playwright install chromium)
deploy/images/test-upgrade.sh
```

When publishing a fork, the workflow uses its own repository owner and the job's short-lived token. Check [package visibility and access](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility) for each package. A public repository may still have private packages. Use read-only registry credentials for restricted packages. Keep credentials out of chart values, source and image layers.
