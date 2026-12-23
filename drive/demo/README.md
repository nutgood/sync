# Recreate the Drive walkthrough

[Verify Drive](../../docs/impl/drive-verification.md) · [Run the SQLite example](../../docs/impl/sqlite-example.md)

This is an opt-in recording suite. The Svelte application and the regular
Playwright suite do not load it. It uses the same [temporary server fixture](../tests/fixtures.ts)
as the browser tests. It creates disposable accounts, exercises the compiled
application and runs Rust programs against temporary hosts. The terminal
scenes present source excerpts and recorded program output. The billion-node
chart reads the [saved benchmark](../../docs/impl/benchmarks/drive-compact.json).
The million-node run is repeated and checked against that data.

The demo needs the [source build tools](../INSTALL.md#host-prerequisites-and-commands),
a recent Chromium, Python 3.13 with venv and pip, libsndfile, and FFmpeg
with ffprobe, libvpx, libass, libx264 and AAC. The reference recording used
FFmpeg 8.1.3 and local speech synthesis. Allow several GiB for the footage
and separate space for the Cargo builds. Run these steps in one shell on
Linux from the repository root.

## Prepare the application

Use a fresh private output directory for a new recording. Setup links,
passwords, recovery groups, invitation URLs and pairing codes are masked
in the camera. Only use test data. Keep raw frames and failure logs private.
Leave Playwright tracing, browser debug logs and protocol tracing disabled.

```sh
set -eu
umask 077
root="$PWD"
export CARGO_TARGET_DIR="$root/target"
export DRIVE_FILM="$root/target/drive-film"
export DRIVE_BIN="$CARGO_TARGET_DIR/drive-bundle/drive"
export DRIVE_TEST_BUNDLE=1
unset DRIVE_PUBLIC_URL DRIVE_TRUST_PROXY FSYNC_E2E_TRACE DEBUG
mkdir -p "$DRIVE_FILM"
./drive.sh bundle
(cd drive && ./node_modules/.bin/playwright install chromium)
npm install --prefix "$DRIVE_FILM/fonts" --ignore-scripts @fontsource/ibm-plex-mono@5.2.7
```

For an existing bundle, set `DRIVE_BIN` to the absolute path of the
extracted executable and install dependencies with `(cd drive && npm ci)`.
If using system Chromium, set `DRIVE_BROWSER_PATH` to its absolute path
and skip the Playwright browser download.

Warm the Cargo build cache before recording. This keeps compilation
outside the time limits for the program output scenes.

```sh
cargo build --locked -p fsync-e2e --examples
cargo test --locked --no-run -p fsync-crypto --lib
cargo test --locked --no-run -p fsync-e2e --test e2e
cargo build --locked --release -p fsync-e2e --example sqlite_bench
cargo build --locked --release -p fsync-bench
```

## Record the scenes

```sh
cd "$root/drive"
./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
node demo/stage.mjs
cd "$root"
```

[film.ts](film.ts) records the pages through Chromium's DevTools protocol
and [stage.mjs](stage.mjs) renders the surrounding chapter headings and
device labels. The names identify browser profiles or viewport sizes.
[recovery.demo.ts](recovery.demo.ts) deliberately stalls uploads, aborts a
chunk request during a download and supplies a browser-private destination
in place of the native save dialog. It also simulates session expiry and a
worker error. The assertions check how the unmodified app handles each case.
Two tabs in one profile use the shared worker. Selective network failures
and worker crashes use the dedicated-worker fallback so Playwright can
control the affected browser without disconnecting the other participants.

- Set `DEMO_REHEARSE=1` on the Playwright command to exercise the flows
  without saving frames. This skips camera movement and shortens pauses.
- Pass a spec name to Playwright to redo one part of the film. For example,
  `FILM_SCENES='^02-1[78]$'` with `recovery.demo.ts` repeats the scenario
  but replaces only two scenes. Each capture overwrites its own directory.
  Rerun staging and narration after changes. Unset both variables for a
  complete recording.
- The chapter and scene numbers determine the final playback order.
  Update `CHAPTER_LENGTHS` and the guide entries when adding scenes or chapters.

## Narrate, render and verify

The two model files come from the Kokoro ONNX version 1.0 release. They
stay in the private build directory. The recording uses the English
`af_heart` voice. No text or audio is sent to a hosted speech service.

```sh
cd "$DRIVE_FILM"
python3.13 -m venv narration
. narration/bin/activate
python -m pip install kokoro-onnx==0.6.1 onnxruntime==1.32.0 numpy==2.5.5 \
  soundfile==0.14.0 'fonttools[woff]==4.69.1' brotli==1.2.1
release=https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0
curl -fL -o kokoro-v1.0.onnx "$release/kokoro-v1.0.onnx"
curl -fL -o voices-v1.0.bin "$release/voices-v1.0.bin"
sha256sum -c - <<'EOF'
7d5df8ecf7d4b1878015a32686053fd0eebe2bc377234608764cc0ef3636a6c5  kokoro-v1.0.onnx
bca610b8308e8d99f32e6fe4197e7ec01679264efed0cac9140fe9c29f1fbf7d  voices-v1.0.bin
EOF
export PYTHONDONTWRITEBYTECODE=1
python "$root/drive/demo/narrate.py"
python "$root/drive/demo/finish.py" --jobs 3
python "$root/drive/demo/verify.py"
```

The output is in `$DRIVE_FILM/edit`. The MP4 includes H.264 video at
1920 × 1080 and 25 fps, AAC narration, chapter markers and visible
captions. The SRT and Markdown transcript are searchable. The JSON timeline
is an intermediate used for verification. For a short review export, use
`finish.py --only '^09-' --name planner` from the same directory.

The verifier checks the subtitle text and timing, chapter boundaries,
frame counts and track lengths, decodes the entire movie, and checks the
heading and active screen areas on each frame. Review the result for
readability and private values before copying the three deliverables
into [the walkthrough directory](../../docs/impl/drive/). Performance
numbers and action timings can vary between recordings.

## Record the SQLite example separately

The short SQLite walkthrough imports
the [Rust sample](../tests/data/Music.sqlite), merges two offline updates
and passes the exported file to the SQLite CLI. Install a recent `sqlite3`
on the recording host. The example runs it with `-readonly` and a private
working copy. Use the same shell as above with the Python environment
active. Keep the two sets of scenes in separate directories.

```sh
(
  export DRIVE_MUSIC_DEMO=1
  main="$DRIVE_FILM"
  export DRIVE_FILM="$main/music"
  mkdir -p "$DRIVE_FILM"
  for file in fonts kokoro-v1.0.onnx voices-v1.0.bin voice; do
    ln -sfn "$main/$file" "$DRIVE_FILM/$file"
  done
  cd "$root/drive"
  ./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
  node demo/stage.mjs
  cd "$DRIVE_FILM"
  python "$root/drive/demo/narrate.py"
  python "$root/drive/demo/finish.py" --jobs 3 --name music-demo
  python "$root/drive/demo/verify.py" --name music-demo
)
```

The video and subtitle files are in `$DRIVE_FILM/music/edit`. The
[step-by-step exercise](../../docs/impl/sqlite-example.md#continue-in-drive)
includes both update statements.

## Record the self-hosting walkthrough

The [hosting suite](host.short.ts) creates a disposable Compose project
with PostgreSQL 19 and Dex, signs into Drive through OpenID Connect,
connects an independent service client and exercises the admin console.
The last two scenes summarize successful backup and failover checks from
the same build. Record those checks first.

Use a Linux host with Docker Compose supporting `!reset`, the
`mkpasswd` utility with bcrypt support, kind, kubectl and Helm. Prepare a
[disposable kind cluster and CloudNativePG operator](../../charts/sync/README.md#first-installation).
Replace `my-cluster` below with the disposable cluster name. The chart test
replaces a database primary inside a new test namespace.

Run in the same shell with the Python environment active. Keep Docker
and the local browser on the same machine. The
[test stack](../tests/host-stack.ts) uses loopback HTTP, a random test password
and a temporary provider configuration. Drive uses automatic device unlock.
The recording also switches the administrator to a subject-restricted Dex policy.
It removes its own containers,
volumes and service credentials on exit.

```sh
(
  set -eu
  cd "$root"
  cluster=my-cluster
  export DRIVE_HOST_DEMO=1
  export DRIVE_DEMO_IMAGE=sync-host:local
  export DRIVE_SERVICE_BIN="$CARGO_TARGET_DIR/release/fsync-service"
  main="$DRIVE_FILM"
  export DRIVE_FILM="$main/hosting"
  mkdir -p "$DRIVE_FILM"
  for file in fonts kokoro-v1.0.onnx voices-v1.0.bin voice; do
    ln -sfn "$main/$file" "$DRIVE_FILM/$file"
  done

  cargo build --locked --release -p fsync-client-native --bin fsync-service
  docker build -t "$DRIVE_DEMO_IMAGE" -f Dockerfile.drive .
  kind load docker-image "$DRIVE_DEMO_IMAGE" --name "$cluster"
  ./drive.sh test-compose tests/compose-postgres.smoke.ts --reporter=list \
    >"$DRIVE_FILM/compose-test.log" 2>&1
  DRIVE_TEST_KIND_CONTEXT="kind-$cluster" DRIVE_TEST_HELM_IMAGE="$DRIVE_DEMO_IMAGE" \
    ./drive.sh test-helm --reporter=list >"$DRIVE_FILM/helm-test.log" 2>&1

  cd "$root/drive"
  ./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
  node demo/stage.mjs
  cd "$DRIVE_FILM"
  python "$root/drive/demo/narrate.py"
  python "$root/drive/demo/finish.py" --jobs 3 --name host-demo
  python "$root/drive/demo/verify.py" --name host-demo
)
```

The MP4 and captions are in `$DRIVE_FILM/hosting/edit`. If a check fails,
inspect its private log in `$DRIVE_FILM/hosting` before recording. The
camera reads the test name and pass summary from each log. Keep the
original logs, authentication material and raw scenes out of the repository.

## Record native app pairing

The [native app walkthrough](apps.short.ts) signs into the disposable
Dex server with two public clients. The Rust CLI asks Drive to approve
each device, writes separate files and downloads them after a restart.
The admin console then verifies the user's three application namespaces.

Use the same Linux Compose and `mkpasswd` prerequisites as the hosting film.
This shorter recording needs no Kubernetes cluster or saved test logs.
The CLI, provider and browser share a machine. Keep the recording directory
private, and leave the narration environment active.

```sh
(
  set -eu
  cd "$root"
  export DRIVE_APPS_DEMO=1
  export DRIVE_DEMO_IMAGE=sync-host:local
  export DRIVE_NATIVE_BIN="$CARGO_TARGET_DIR/release/fsync"
  main="$DRIVE_FILM"
  export DRIVE_FILM="$main/apps"
  mkdir -p "$DRIVE_FILM"
  for file in fonts kokoro-v1.0.onnx voices-v1.0.bin voice; do
    ln -sfn "$main/$file" "$DRIVE_FILM/$file"
  done
  cargo build --locked --release -p fsync-client-native --features oidc --bin fsync
  docker build -t "$DRIVE_DEMO_IMAGE" -f Dockerfile.drive .
  cd "$root/drive"
  ./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
  node demo/stage.mjs
  cd "$DRIVE_FILM"
  python "$root/drive/demo/narrate.py"
  python "$root/drive/demo/finish.py" --jobs 3 --name apps-demo
  python "$root/drive/demo/verify.py" --name apps-demo
)
```

The output is in `$DRIVE_FILM/apps/edit`. To try the same flow with your own
provider, follow [the CLI sign-in guide](../../docs/oidc.md#pair-a-rust-client-with-drive).

## Record Office editing and recovery

The [Office recording](office.short.ts) creates OpenDocument files, uploads
generated Word, Excel and PowerPoint examples, tests search and edits across
paired devices and exports a PDF. It stops a disposable server during an
edit and checks a saved file after reconnecting. The last chapter uses the
[verified Office mirror](../../docs/impl/office.md#local-mirror) and a
Chromium build with WebGL in a worker. Keep the mirror outside the checkout.
Use the same Python environment and standalone application as above.

```sh
(
  set -eu
  cd "$root"
  export DRIVE_OFFICE_DEMO=1
  main="$DRIVE_FILM"
  export DRIVE_FILM="$main/office"
  export DRIVE_TEST_OFFICE_DIR="$main/office-mirror"
  mkdir -p "$DRIVE_FILM"
  for file in fonts kokoro-v1.0.onnx voices-v1.0.bin voice; do
    ln -sfn "$main/$file" "$DRIVE_FILM/$file"
  done
  ./drive.sh office "$DRIVE_TEST_OFFICE_DIR"
  python -m pip install python-docx==1.2.0 openpyxl==3.1.5 python-pptx==1.0.2
  python drive/demo/office-samples.py
  cd drive
  ./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
  node demo/stage.mjs
  cd "$DRIVE_FILM"
  python "$root/drive/demo/narrate.py"
  python "$root/drive/demo/finish.py" --jobs 3 --name office-demo
  python "$root/drive/demo/verify.py" --name office-demo
)
```

The video and subtitles are in `$DRIVE_FILM/office/edit`. The samples
and downloaded editor components stay in private build directories.

## Performance walkthrough

The [four performance chapters](scale.short.ts) use the
[offline report](../../docs/impl/benchmarks/README.md). They show the
transfer measurements, local draft volume, realtime delivery, API
throughput, latency and metadata estimates. The browser stays offline
throughout. This recording requires no server binary or accounts.

Use a separate output directory and the browser, narration environment,
fonts and voice files from the previous steps. To rehearse without writing
frames, set `DEMO_REHEARSE=1` for the Playwright command only.

```sh
(
  set -eu
  main="$DRIVE_FILM"
  export DRIVE_SCALE_DEMO=1 DRIVE_FILM="$main/performance"
  mkdir -p "$DRIVE_FILM"
  for file in fonts kokoro-v1.0.onnx voices-v1.0.bin voice; do
    ln -sfn "$main/$file" "$DRIVE_FILM/$file"
  done
  cd "$root/drive"
  npm run report -- "$DRIVE_FILM/sync-performance.html"
  node demo/performance/check.mjs "$DRIVE_FILM/sync-performance.html"
  node demo/performance/export.mjs "$DRIVE_FILM/sync-performance.html"
  ./node_modules/.bin/playwright test --config playwright.demo.ts --output="$DRIVE_FILM/results"
  node demo/stage.mjs
  cd "$DRIVE_FILM"
  python "$root/drive/demo/narrate.py"
  python "$root/drive/demo/finish.py" --jobs 3 --name scale-demo
  python "$root/drive/demo/verify.py" --name scale-demo
)
```

The interactive report and PDF are in `$DRIVE_FILM/performance`. The
video and English captions are in its `edit` subdirectory.
