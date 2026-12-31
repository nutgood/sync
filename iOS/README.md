# Drive for iOS

A SwiftUI client for iPhone, iPhone Duo and iPad, targeting iOS 27.
It links the same Rust worker as Drive for Mac. Compact windows use tabs
and wide windows use a sidebar. The app keeps one session and separate
navigation paths while the available width changes.

## Try the simulator build

Use an Apple silicon Mac with Xcode 27, an iOS 27 Simulator runtime,
Rust and the simulator target. The release app has no test
account, bundled server or embedded sign-in credentials.

```sh
rustup target add aarch64-apple-ios-sim
./iOS/build.sh simulator
xcrun simctl list devices available
```

Boot a simulator you control, replace `$UDID` with that simulator's
identifier and install the app. If using an unpacked simulator archive,
pass its `Drive.app` directory to the install command instead.

```sh
xcrun simctl install "$UDID" iOS/build/Build/Products/Release-iphonesimulator/Drive.app
xcrun simctl launch "$UDID" org.fsync.drive.ios
```

The command-line simulator build uses an ad hoc signature and a local
simulator-only application identifier for Keychain access. It cannot run
on a physical phone. For an unsigned device build install the
`aarch64-apple-ios` target and run `./iOS/build.sh device`. To install
on hardware, use Xcode with your own signing team and provisioning.
The scripts do not select an Apple account.

To share a Simulator build, run `./iOS/package.sh`. It builds the release
app, includes dependency notices, unpacks the ZIP and checks the signature
and contents. In the download directory, check the checksum and install
the app on your booted simulator.

```sh
shasum -a 256 -c Drive-iOS-arm64-Simulator.zip.sha256
ditto -x -k Drive-iOS-arm64-Simulator.zip .
xcrun simctl install "$UDID" Drive-Simulator/Drive.app
```

The [iOS workflow](../.github/workflows/ios.yml) builds both targets and
publishes the Simulator archive and checksum for 14 days on pushes. The
job summary lists which simulator tests ran and which runtimes were absent.
The job fails if the runner can't test an iPhone. A missing Duo or iPad run
is a warning. `python3 -B iOS/Tests/test_models.py` checks that selection.

## Connect and use Drive

Enter the HTTPS URL you use to open Drive. The app discovers a split
Sync origin or accepts an explicit API address. With OIDC, use the system
browser and a Drive web build that handles the iOS callback. The identity
provider keeps the existing web redirect. Approve the new device from an
existing client or use your recovery file for encrypted spaces.

- Navigate folders, search, sort, star items, move files within a space,
  upload from Files and save a copy with the system share sheet. Review
  the destination’s confidentiality before copying across spaces.
- Open a collaborative document to edit its text. Drive preserves rich
  formatting, fields and lists. For UTF-8 notes, Markdown and delimited
  files up to 128 KiB choose **Edit text**. A concurrent replacement of
  a regular file blocks saving over it. Share the draft before closing.
  Drive recovers unsaved text if your session ends, iOS closes the app or
  the app crashes. Sign in again if asked, then save it or share a copy.
  See [unsaved text](#unsaved-text) for what is stored.
- Choose **Keep Offline** on a file or folder at the top of My Drive.
  Open the downloaded files from **Offline**. The mirror is private to
  the app. A file exported to Files is a separate copy. Disconnecting
  deletes offline copies and Recovered Files. Keep a copy outside Drive
  first if you need to retain local bytes.
- The player requests version-checked ranges for compatible MP4, MOV,
  M4V and audio files. It can seek without creating an offline download.
  Codec support depends on the device. Choose **Download and share** for
  a complete copy. Quick Look and previews of historical revisions use a
  temporary local file.
- **Activity** shows speed, pending operations and local history. Choose
  **Cancel upload** next to a change the server refuses. Drive first saves
  contents that exist only on this device to **Recovered Files**. Open them
  from Activity or Settings to share a copy or save it to Files.
- If another device removes this one, or you're signed out, Drive can't
  send its queue. **Disconnect** then saves contents that exist only here
  to **Recovered Files** and stops, so that you can share them first. The
  sign-in screen opens them. Disconnect again to delete everything. If a
  copy fails, you decide whether to disconnect without it.
- **Settings** includes Trash, device approval, storage and publication.
  Resume the app to refresh after suspension. This preview makes no
  guarantee of continuous uploads while iOS suspends the process.

## Unsaved text

While a draft has edits, Drive seals the text, the text it started from
and the file's name and location with AES-GCM. It writes this file at most
one second after an edit and again when you leave the app. A crash can lose
that last second. The key is derived from the profile's Keychain key, which
never leaves the device. iOS backups exclude the file. Its size is visible
to anyone who can read the app's storage.

- Drive opens the text only after the worker reports the same server and
  account. If the session has expired, sign in again first. A removed
  device can still open its own text, so that you can share a copy.
- A recovered draft can be saved only if the file still holds the text it
  started from. Otherwise share a copy, then discard the draft.
- Drive deletes the file when you discard the draft, when the server
  confirms the save, or when you disconnect. If the app stops during a
  disconnect you confirmed, the next launch deletes the text.
- The editor warns you if the text can't be stored, for example because
  the device is full.

## Reproduce the integration test

The tests use Python 3 and `jq`. Run `./iOS/test.sh both` for iPhone 17 Pro
and iPhone Duo with both Simulator images installed. The script picks
the newest available iOS 27 runtime for each device. The Duo uses its own
image, which can have a different minor version. Use `all` to also
exercise the regular-width layout on iPad mini. You can select several
models, such as `./iOS/test.sh duo tablet`, and build the app just once.
The tablet test also switches between the sidebar
and compact tabs while a nested folder is open. All three runs navigate
to Activity, Devices, Trash and Storage, then return to the same folder.
The harness captures the native My Drive navigation bar and list headers
at the default text size and at the first three accessibility sizes.
The iPad run checks the actual pixels for the titles below the tab bar,
the My Drive encryption subtitle, the Done button and the search count.
It uses Vision on a local Mac. Hosted runners use Tesseract with the same
position and text checks because Vision can fail on headless Macs. To
repeat the hosted check with Tesseract and its English data installed,
run `DRIVE_IOS_TESSERACT="$(command -v tesseract)" ./iOS/test.sh tablet`.

The simulator run also ends a session under an edited document, brings the
draft back and saves it, and cancels a download by closing its task. It
then ends the process with unsaved text open, recovers the text in a new
one, disconnects with unsaved text and checks a third launch for leftovers.
Synthetic accounts and servers check that nobody else's text opens.

The simulator doesn't enforce file protection and can't show the app
switcher. On a device, edit a document, lock the screen for a minute, force
quit Drive and check that the text returns. Then open a preview and an
editor, go to the app switcher and check that Drive shows only its mark.

Each test creates a temporary simulator and removes it on exit. The test
uses an isolated local server and a second SDK
client. It checks sign-in, subfolders, collaborative edits, a move, a copy
across confidentiality modes, relaunch and offline reading. The test driver
is compiled only for the test configuration on Simulator. It keeps that
simulator awake during the exercise and restores its idle setting on exit.

The unattended Duo run leaves the simulator in its initial posture.
The runner finds Drive's data folder after installation, while the
simulator is still running. A slow lookup can use the full four minutes
allowed for this step. If the tool reports an error sooner, the runner
can try again within the same four minutes. It prints the time and
attempt count in CI and keeps the folder path private.
It then shuts down the simulator and starts it again when
the test files are ready. It checks that the folder still exists on
the same device before it copies the files and launches Drive. This
avoids a second lookup while the simulator is starting up.
Once Drive shows the welcome screen, the runner waits up to two minutes
for two display checks to agree on the same lit panel. Each screenshot
normally has 80 seconds for both display checks, capture and validation.
If the screenshot command times out, the runner starts again with a
fresh display check. It also retries if that command or a display query
before capture takes at least 50 seconds and fails or finishes too late.
In these cases, all attempts share one deadline of 190 seconds from
the original start. This allows for two 55-second tool timeouts and
one full capture. The check after capture cannot extend the deadline.
The test app waits up to 240 seconds, including time for the host to
start the script and acknowledge the picture.
If the active panel changes during capture, the runner discards that
frame and tries again. Run `python3 -B iOS/Tests/test_duo.py` to check these
rules and the time limits without a simulator.

For the inner display, run `./iOS/test.sh duo-inner`. Select the newly
created **Drive test** device named in the terminal, then click **Open**
below the bezel in [Device Hub](https://developer.apple.com/documentation/xcode/interacting-with-your-app-in-device-hub).
The test waits up to two minutes for the inner screen before starting
the round trip. It verifies the active display before and after capture
and writes `duo-inner-*.png` separately. The simulator reports which screen
is active. This test makes no assertion about the exact hinge angle.

For a playback and seek check, generate a silent test clip with FFmpeg
and libx264. The measurements count bytes passed to the player and exclude
HTTP overhead or the backing store's chunk reads.

```sh
mkdir -p iOS/build
./iOS/Scripts/test-movie.sh iOS/build/motion.mp4
DRIVE_IOS_MEDIA="$PWD/iOS/build/motion.mp4" ./iOS/test.sh all
```

Screenshots go to `iOS/build/screenshots`. The harness uses the application
model to drive operations. It does not exercise every touch target, an
external OIDC provider or a hardware posture transition.
