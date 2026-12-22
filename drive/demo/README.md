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
