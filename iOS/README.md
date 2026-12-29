# Drive for iOS

A SwiftUI client for iPhone, iPhone Duo and iPad, targeting iOS 27.
It links the same Rust worker as Drive for Mac. Compact windows use tabs
and wide windows use a sidebar. The app keeps one session and separate
navigation paths while the available width changes.

## Try the simulator build

Use an Apple silicon Mac with Xcode 27.2, an installed iOS 27.2 Simulator
runtime, Rust and the simulator target. The release app has no test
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
  If your session ends while you edit, Drive keeps the text in memory.
  Sign in again to save it, or share a copy. Quitting the app or
  disconnecting discards it.
- Choose **Keep Offline** on a file or folder at the top of My Drive.
  Open the downloaded files from **Offline**. The mirror is private to
  the app. A file exported to Files is a separate copy. Keep a copy
  outside Drive before disconnecting if you need to retain local bytes.
- The player requests version-checked ranges for compatible MP4, MOV,
  M4V and audio files. It can seek without creating an offline download.
  Codec support depends on the device. Choose **Download and share** for
  a complete copy. Quick Look and previews of historical revisions use a
  temporary local file.
- **Activity** shows speed, pending operations and local history.
  **Settings** includes Trash, device approval, storage and publication.
  Resume the app to refresh after suspension. This preview makes no
  guarantee of continuous uploads while iOS suspends the process.

## Reproduce the integration test

The tests use Python 3 and `jq`. Run `./iOS/test.sh both` for iPhone 17 Pro
and iPhone Duo with the two 27.2 runtimes installed. Use `all` to also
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
can't check the app switcher. On a device, open a preview and an editor,
go to the app switcher and check that Drive shows only its mark.

Each test creates a temporary simulator and removes it on exit. The test
uses an isolated local server and a second SDK
client. It checks sign-in, subfolders, collaborative edits, a move, a copy
across confidentiality modes, relaunch and offline reading. The test driver
is compiled only for the test configuration on Simulator. The unattended
Duo run uses the simulator's initial posture and captures the active panel.
If the active panel changes during capture, the test discards that frame
and tries again. Run `python3 -B iOS/Tests/test_duo.py` to check these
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
