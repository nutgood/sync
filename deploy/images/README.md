# Container images

The [image workflow](../../.github/workflows/images.yml) builds Linux amd64 and arm64 on native runners. It runs [smoke tests](check.sh) against the actual non-root, read-only runtime images. A pull request can build and test. Only main and version tags can publish from the repository. The publishing job imports the exact tested images, creates registry indexes, verifies both platforms and runs the pulled amd64 images before promotion.

Publication also requires the [PostgreSQL recovery drills](../../scripts/test-postgres-failover.py) and deployment checks. The amd64 job runs [browser tests](../compose/README.md#rehearse-recovery-and-replica-handoff) on the built images before exporting them. Those tests restore a matched backup and replace the elected worker in a three-API installation.

| Image | Port | Contents |
| --- | --- | --- |
| `ghcr.io/nutgood/sync` | 8080 | Sync API and operator console |
| `ghcr.io/nutgood/drive` | 8081 | Static Svelte / WebAssembly app, with the API origin supplied at startup |
| `ghcr.io/nutgood/sync-host` | 8080 | Combined server for a single origin |

Main builds publish `main`, `latest` and `sha-<40-character-commit>`. Version tags add their own tag. Use the digest from the successful run's **release-manifest** artifact or a release's `images.txt` to pin a deployment. An index digest works for both architectures. Record the matching source revision and all digests for rollback. Verify publisher identity before installation. For example, with [GitHub CLI](https://docs.github.com/en/actions/how-tos/secure-your-work/use-artifact-attestations/use-artifact-attestations) and the downloaded manifest, run

```sh
while read -r image; do
  gh attestation verify "oci://$image" --repo nutgood/sync
done < images.txt
```

For [Compose](../compose/README.md), set `SYNC_IMAGE` to the pinned combined image. For [separate origins](../../docs/browser-apps.md), set `SYNC_API_IMAGE` and `DRIVE_WEB_IMAGE` instead. Pull the selected images before starting, then run Compose with `up -d --wait --no-build`. Use [the Helm chart](../../charts/sync/README.md#separate-drive-and-sync) with `image.repository`, `image.digest` and the equivalent `web.image` fields. Keep API, browser and operator origins stable across upgrades.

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

## Reproduce the build

The publication job waits for native image tests on both architectures, the Compose and Helm render checks, the storage tests and the [PostgreSQL file recovery drills](../../docs/scale.md#check-file-safety-when-replication-stalls).

Run from the repository root with Bash, Docker Buildx, curl and gzip. No registry credentials are required to build locally.

```sh
REVISION=$(git rev-parse HEAD) docker buildx bake -f deploy/images/docker-bake.hcl --load
deploy/images/check.sh
deploy/images/export.sh "$(docker image inspect --format '{{.Architecture}}' sync-ci/sync:local)" dist
```

When publishing a fork, the workflow uses its own repository owner and the job's short-lived token. Check [package visibility and access](https://docs.github.com/en/packages/learn-github-packages/configuring-a-packages-access-control-and-visibility) for each package. A public repository may still have private packages. Use read-only registry credentials for restricted packages. Keep credentials out of chart values, source and image layers.
