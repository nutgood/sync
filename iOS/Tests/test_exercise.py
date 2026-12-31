"""Check the Simulator test handshake without Xcode or an Apple account."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

EXERCISE = Path(__file__).resolve().parents[1] / "Scripts" / "exercise.sh"


class Exercise(unittest.TestCase):
    def exercise(self, progress, *, hosted=True, phone="iphone", display_status=0, lookup="ready"):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            simulator = "57A23DDE-B1AA-4F3F-BC96-427D36622A34"
            data = root / simulator / "data/Containers/Data/Application/test"
            cache = data / "Library/Caches"
            cache.mkdir(parents=True)
            fixture = root / "fixture.json"
            fixture.write_text("{}")
            # Only a stubbed xcrun sees the simulated device identifier.
            xcrun = root / "xcrun"
            xcrun.write_text("""#!/bin/sh
set -eu
case "$2" in
    bootstatus)
        test "$DRIVE_PHONE" = duo
        test "$3" = "$DRIVE_SIMULATOR"
        test "$4" = -b
        if [ "$RESULT" = boot-failure ]; then exit 29; fi
        touch "$APP_DATA/booted" ;;
    get_app_container)
        if [ "$DRIVE_PHONE" = duo ]; then test -f "$APP_DATA/booted"; fi
        test "$3" = "$DRIVE_SIMULATOR"
        test "$4" = org.fsync.drive.ios
        test "$5" = data
        if [ "$LOOKUP" = delayed ] && [ ! -f "$APP_DATA/first-lookup" ]; then
            test ! -e "$APP_DATA/Library/Caches/loopback.json"
            touch "$APP_DATA/first-lookup"
            echo "private-simulator-path" >&2
            exit 2
        fi
        if [ "$LOOKUP" = wrong-device ]; then echo "$DRIVE_IOS_SCREENSHOTS/wrong"; exit 0; fi
        echo "$APP_DATA" ;;
    launch)
        touch "$APP_DATA/launched"
        if [ "$LOOKUP" = wrong-device ] || [ "$LOOKUP" = failed-helper ]; then exit 31; fi
        cache="$APP_DATA/Library/Caches"
        if [ "$RESULT" = display ]; then
            test "$SIMCTL_CHILD_DRIVE_PHONE" = duo
            test "$SIMCTL_CHILD_DRIVE_SIMULATION" = 1
        fi
        if [ -f "$cache/loopback.json" ]; then
            rm "$cache/loopback.json"
            printf %s "$RESULT" > "$cache/progress"
        else
            echo done > "$cache/progress"
        fi ;;
    terminate)
        if [ "$RESULT" = display ]; then
            test -f "$APP_DATA/Library/Caches/display-ready"
        fi ;;
    io)
        if [ "$RESULT" = 'capture truncated' ]; then exit 0; fi
        if [ "$RESULT" = 'capture unconfirmed' ]; then
            echo simulated > "$6"
            ln -s "$APP_DATA/missing/file" "$APP_DATA/Library/Caches/captured-unconfirmed"
            echo done > "$APP_DATA/Library/Caches/progress"
            exit 0
        fi
        exit 17 ;;
    *) exit 19 ;;
esac
""")
            xcrun.chmod(0o700)
            if progress == "display":
                # Stand in for the display check. The app must already have
                # started, and no screenshot may be requested yet.
                query = root / "python3"
                query.write_text("""#!/bin/sh
set -eu
test "$1" = -B
test "${2##*/}" = duo.py
if [ "$3" = --app-data ]; then
    if [ "$LOOKUP" = failed-helper ]; then echo "$APP_DATA"; exit 23; fi
    exec "$PYTHON" "$@"
fi
test "$3" = --wait-active
cache="$APP_DATA/Library/Caches"
test "$(cat "$cache/progress")" = display
test ! -e "$cache/display-ready"
if [ "$DISPLAY_STATUS" != 0 ]; then exit "$DISPLAY_STATUS"; fi
echo done > "$cache/progress"
""")
                query.chmod(0o700)
            result = subprocess.run(
                ["bash", EXERCISE, fixture], capture_output=True, text=True, timeout=10,
                env={"PATH": str(root) + os.pathsep + os.environ["PATH"],
                     "DRIVE_SIMULATOR": simulator, "DRIVE_PHONE": phone, "DISPLAY_STATUS": str(display_status),
                     "DRIVE_IOS_SCREENSHOTS": str(root), "APP_DATA": str(data),
                     "RESULT": progress, "LOOKUP": lookup, "PYTHON": sys.executable,
                     "GITHUB_ACTIONS": "true" if hosted else "false"},
            )
            if lookup in ("wrong-device", "failed-helper"):
                self.assertFalse((cache / "loopback.json").exists())
                self.assertFalse((data / "launched").exists())
            return result

    def test_installed_duo_waits_for_the_app_container_after_boot(self):
        result = self.exercise("done", phone="duo", lookup="delayed")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Verified duo", result.stdout)
        self.assertNotIn("private-simulator-path", result.stdout + result.stderr)
        result = self.exercise("done", phone="duo", lookup="wrong-device")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("Duo app data located", result.stdout)
        self.assertIn("duo - locate app data", result.stderr)
        self.assertNotIn("Verified", result.stdout)

    def test_container_helper_failure_stops_even_if_it_printed_a_path(self):
        result = self.exercise("display", phone="duo", lookup="failed-helper")
        self.assertEqual(result.returncode, 23, result.stderr)
        self.assertNotIn("Duo app data located", result.stdout)
        self.assertIn("duo - locate app data", result.stderr)
        self.assertNotIn("Verified", result.stdout)

    def test_only_a_rebooted_duo_retries_a_missing_container(self):
        for phone in ("iphone", "tablet", "duo-inner"):
            with self.subTest(phone=phone):
                result = self.exercise("done", phone=phone, lookup="delayed")
                self.assertEqual(result.returncode, 2)
                self.assertIn(phone + " - locate app data", result.stderr)

    def test_duo_checks_the_display_after_launch_and_reports_failures(self):
        result = self.exercise("display", phone="duo")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Verified duo", result.stdout)
        result = self.exercise("display", phone="duo", display_status=21)
        self.assertEqual(result.returncode, 21, result.stderr)
        self.assertIn("duo - wait for display", result.stderr)
        self.assertNotIn("Verified", result.stdout)

    def test_installed_duo_must_boot_before_launch(self):
        result = self.exercise("boot-failure", phone="duo")
        self.assertEqual(result.returncode, 29, result.stderr)
        self.assertIn("duo - boot installed Duo", result.stderr)
        self.assertNotIn("Verified", result.stdout)
        result = self.exercise("restart", phone="duo-inner")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_hosted_failure_includes_the_stage_but_no_fixture_details(self):
        result = self.exercise("failed timeout waiting for sync\nready test-file-name")
        self.assertEqual(result.returncode, 1)
        self.assertIn("::error", result.stderr)
        self.assertIn("iphone", result.stderr)
        self.assertIn("timeout waiting for sync", result.stderr)
        self.assertNotIn("test-file-name", result.stderr + result.stdout)

    def test_unrecognized_status_does_not_become_an_annotation(self):
        for line in ("failed old format includes test-file-name",
                     "failed bad:stage\n::notice::test-file-name"):
            result = self.exercise(line)
            self.assertEqual(result.returncode, 1)
            self.assertNotIn("test-file-name", result.stdout + result.stderr)
            self.assertNotIn("::notice", result.stdout + result.stderr)

    def test_local_failure_keeps_the_detail(self):
        result = self.exercise("failed browse\nready details", hosted=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("ready details", result.stderr)
        self.assertNotIn("::error", result.stderr)

    def test_capture_failure_preserves_the_tool_exit_code(self):
        result = self.exercise("capture spaces")
        self.assertEqual(result.returncode, 17)
        self.assertIn("::error", result.stderr)
        self.assertIn("capture spaces", result.stderr)

    def test_capture_steps_distinguish_missing_image_and_acknowledgement(self):
        for name, stage in (("truncated", "check screenshot"), ("unconfirmed", "acknowledge screenshot")):
            with self.subTest(name=name):
                result = self.exercise("capture " + name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("iphone - " + stage + " " + name, result.stderr)

    def test_relaunch_does_not_report_an_error(self):
        result = self.exercise("restart")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Verified iphone", result.stdout)
        self.assertNotIn("::error", result.stderr)


if __name__ == "__main__":
    unittest.main()
