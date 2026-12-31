"""Exercise the Duo capture handshake without requiring Xcode or a display."""

import contextlib
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "Scripts"))
import duo


SIZES = {1: (1398, 2034), 3: (2007, 2853)}


def report(active):
    # Both panels can be lit during startup. The primary one can be inactive.
    return json.dumps({"info": {"outcome": "success"}, "result": {"displays": [
        {"type": {"integrated": {}}, "displayId": n, "nativeSize": size,
         "primary": n == 1, "active": n == active, "backlightState": "activeOn"}
        for n, size in SIZES.items()
    ]}})


# The handshake reads the dimensions and checks the PNG end marker.
END = b"\0\0\0\0IEND\xae\x42\x60\x82"


def frame(display):
    return b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" + struct.pack(">II", *SIZES[display]) + END


class InstalledApp(unittest.TestCase):
    def test_slow_lookup_can_finish_without_restarting_simctl(self):
        elapsed = 0
        path = "private-simulator-path"

        def lookup(cmd, *, timeout, **kwargs):
            nonlocal elapsed
            self.assertEqual(cmd, ["xcrun", "simctl", "get_app_container", "device", "bundle", "data"])
            elapsed += min(137, timeout)
            if timeout < 137:
                raise subprocess.TimeoutExpired(cmd, timeout)
            return subprocess.CompletedProcess(cmd, 0, stdout=os.fsencode(path + "\n"))

        with patch.object(duo, "time") as clock, patch.object(duo.subprocess, "run", side_effect=lookup) as tool:
            clock.monotonic.side_effect = lambda: elapsed
            with patch.dict(os.environ, GITHUB_ACTIONS="true"):
                with contextlib.redirect_stderr(io.StringIO()) as err:
                    self.assertEqual(duo.app_data("device", "bundle"), path)
        tool.assert_called_once()
        self.assertEqual(err.getvalue().strip(), "Duo data lookup took 137.0s (attempts: 1)")
        self.assertNotIn(path, err.getvalue())

    def test_early_failure_and_stall_share_a_single_lookup_deadline(self):
        now = 0
        limits = []

        def advance(seconds):
            nonlocal now
            now += seconds

        def stall(cmd, *, timeout, **kwargs):
            self.assertEqual(cmd, ["xcrun", "simctl", "get_app_container", "device", "bundle", "data"])
            limits.append(timeout)
            if len(limits) == 1:
                advance(37)
                raise subprocess.CalledProcessError(2, cmd)
            advance(timeout)
            raise subprocess.TimeoutExpired(cmd, timeout)

        with patch.object(duo, "time") as clock, patch.object(duo.subprocess, "run", stall):
            clock.monotonic.side_effect = lambda: now
            clock.sleep.side_effect = advance
            with self.assertRaisesRegex(SystemExit, "simctl timed out"):
                duo.app_data("device", "bundle")
        self.assertEqual(limits, [240, 202])
        self.assertEqual(now, 240)

    def test_container_returned_after_the_deadline_is_not_used(self):
        with patch.object(duo, "time") as clock, patch.object(duo.subprocess, "run") as run:
            clock.monotonic.side_effect = lambda: 241 if run.called else 0
            run.return_value.stdout = b"private-simulator-path\n"
            with self.assertRaisesRegex(SystemExit, "after the deadline") as result:
                duo.app_data("device", "bundle")
            self.assertNotIn("private-simulator-path", str(result.exception))
            run.assert_called_once()

    def test_unavailable_container_reports_only_tool_status_and_timing(self):
        now = 0

        def advance(seconds):
            nonlocal now
            now += seconds

        error = subprocess.CalledProcessError(2, ["xcrun"], stderr=b"private-path")
        with patch.object(duo, "time") as clock, patch.object(duo.subprocess, "run", side_effect=error):
            clock.monotonic.side_effect = lambda: now
            clock.sleep.side_effect = advance
            with self.assertRaisesRegex(SystemExit, "simctl exited with 2") as result:
                duo.app_data("device", "bundle")
        self.assertIn("attempts: 240, elapsed: 240.0s", str(result.exception))
        self.assertNotIn("private-path", str(result.exception))


class Capture(unittest.TestCase):
    def test_unrecognized_backlight_value_stays_out_of_diagnostics(self):
        displays = json.loads(report(1))
        displays["result"]["displays"][0]["backlightState"] = "unexpected-value"
        with self.assertRaisesRegex(duo.Retry, "unavailable") as failure:
            duo.panel(displays, False)
        self.assertNotIn("unexpected-value", str(failure.exception))

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.image = Path(temp.name) / "shot.png"
        self.seconds = 0
        self.panels = iter(())
        self.default = 1
        self.frames = []
        self.report_paths = []
        self.screenshot_paths = []
        self.overrides = iter(())
        self.stderr = io.StringIO()
        self.image_override = None
        self.query_times = iter(())
        self.capture_times = iter(())
        self.start_times = iter(())
        self.query_time = 1
        self.capture_time = 1

    def advance(self, seconds):
        self.seconds += seconds

    def xcrun(self, cmd, *, timeout, **kwargs):
        self.assertFalse(self.image.exists(), "published a frame before confirmation")
        self.advance(next(self.start_times, 0))
        path = Path(cmd[-1])
        self.assertFalse(path.exists(), "reused a stale report or screenshot")
        if cmd[1] == "devicectl":
            self.report_paths.append(path)
            delay = next(self.query_times, self.query_time)
            timeout = min(timeout, int(cmd[cmd.index("--timeout") + 1]))
            panel = next(self.panels, self.default)
            if panel is None:
                raise subprocess.CalledProcessError(1, cmd)
            path.write_text(report(panel) if isinstance(panel, int) else panel)
        else:
            self.assertEqual(cmd[1:5], ["simctl", "io", "test", "screenshot"])
            self.screenshot_paths.append(path)
            delay = next(self.capture_times, self.capture_time)
            self.frames.append(int(cmd[5].split("=")[1]))
            data = next(self.overrides, self.image_override or frame(self.frames[-1]))
            if data is not None:
                path.write_bytes(data)
        self.advance(min(delay, timeout))
        if delay > timeout:
            raise subprocess.TimeoutExpired(cmd, timeout)

    def capture(self, inner=False, *, wait=False):
        with patch.object(duo, "time") as clock, patch.object(duo.subprocess, "run", self.xcrun), \
                contextlib.redirect_stderr(self.stderr):
            clock.monotonic.side_effect = lambda: self.seconds
            clock.sleep.side_effect = self.advance
            duo.run("test", inner, None if wait else self.image)

    def test_slow_queries_and_screenshot_share_one_deadline(self):
        self.query_time, self.capture_time = 14, 40
        self.capture()
        self.assertEqual(self.seconds, 68)
        self.assertEqual(self.image.read_bytes(), frame(1))

    def test_slow_display_tool_can_finish_within_the_capture_budget(self):
        self.query_time, self.capture_time = 34, 8
        self.capture()
        self.assertEqual(self.seconds, 76)
        self.assertEqual(self.frames, [1])
        self.assertEqual(self.image.read_bytes(), frame(1))

    def test_timed_out_query_must_not_supply_the_display(self):
        self.panels = iter([1, 3, 3])
        self.query_times = iter([100, 4, 4])
        self.capture()
        self.assertEqual(self.frames, [3])
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertLess(self.seconds, 80)

    def test_stalled_first_display_query_restarts_the_capture(self):
        # The hosted runner took 93s to report a 55s timeout. Process startup
        # and shutdown do not necessarily count towards the command timeout.
        self.start_times = iter([43])
        self.query_times = iter([100, 4, 4])
        self.panels = iter([1, 3, 3])
        self.capture()
        self.assertIn("before capture: devicectl timed out", self.stderr.getvalue())
        self.assertNotIn(self.report_paths[0], self.report_paths[1:])
        self.assertEqual(self.frames, [3])
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertGreater(self.seconds, 93)
        self.assertLess(self.seconds, 160)

    def test_two_stalls_still_leave_time_to_capture_and_confirm_the_current_display(self):
        # Two stalled lookups on the hosted Mac left just 0.8 s for
        # simctl after a valid third lookup. Discard both stale reports.
        self.start_times = iter([5, 5])
        self.query_times = iter([100, 100, 48.5, 5])
        self.capture_time = 4
        self.panels = iter([1, 1, 3, 3])
        self.capture()
        self.assertEqual(self.frames, [3])
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertEqual(len(set(self.report_paths)), 3)
        self.assertGreater(self.seconds, 160)
        self.assertLess(self.seconds, 190)

    def test_display_tool_can_time_out_before_the_host_or_return_too_late(self):
        for first, delay in [(None, 93), (1, 83)]:
            with self.subTest(first=first):
                self.seconds = 0
                self.image.unlink(missing_ok=True)
                self.start_times = iter([delay])
                self.panels = iter([first, 3, 3])
                self.capture()
                self.assertEqual(self.image.read_bytes(), frame(3))
                self.assertLess(self.seconds, 160)

    def test_short_query_cut_off_at_the_deadline_gets_no_reserve(self):
        self.query_time = 7
        with self.assertRaisesRegex(SystemExit, "outer display is still active"):
            self.capture(inner=True)
        self.assertLessEqual(self.seconds, 80)
        self.assertEqual(self.frames, [])

    def test_display_and_screenshot_timeouts_share_one_reserve(self):
        self.query_times = iter([100, 1, 100])
        self.capture_time = 100
        with self.assertRaisesRegex(SystemExit, "before capture: devicectl timed out"):
            self.capture()
        self.assertGreater(self.seconds, 185)
        self.assertLessEqual(self.seconds, 190)
        self.assertFalse(self.image.exists())

    def test_wait_for_display_gets_no_capture_reserve(self):
        self.query_time = 100
        with self.assertRaisesRegex(SystemExit, "waiting for display: devicectl timed out"):
            self.capture(wait=True)
        self.assertGreater(self.seconds, 119)
        self.assertLessEqual(self.seconds, 120)
        self.assertEqual(self.frames, [])

    def test_stalled_screenshot_restarts_with_a_fresh_display_check(self):
        # A hosted Mac had under three seconds left after simctl timed out.
        # The next display query also took over 35 seconds to start.
        self.query_times = iter([21.85, 4, 1])
        self.capture_times = iter([100, 1])
        self.start_times = iter([0, 0, 36.3])
        self.panels = iter([1, 3, 3])
        self.capture()
        self.assertIn("taking screenshot: simctl timed out", self.stderr.getvalue())
        self.assertEqual(self.frames, [1, 3])
        self.assertNotEqual(*self.screenshot_paths)
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertGreater(self.seconds, 116)
        self.assertLess(self.seconds, 160)

    def test_screenshot_timeout_after_a_slow_query_still_gets_the_reserve(self):
        # Only 45s remain for simctl. It can time out before the 50s threshold
        # for a stalled display query.
        self.query_times = iter([35, 4, 4])
        self.capture_times = iter([100, 4])
        self.panels = iter([1, 3, 3])
        self.capture()
        self.assertEqual(self.frames, [1, 3])
        self.assertNotEqual(*self.screenshot_paths)
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertGreater(self.seconds, 92)
        self.assertLess(self.seconds, 93)

    def test_repeated_screenshot_timeouts_cannot_extend_the_second_deadline(self):
        self.capture_time = 100
        with self.assertRaisesRegex(SystemExit, "taking screenshot: simctl timed out"):
            self.capture()
        self.assertGreater(self.seconds, 185)
        self.assertLessEqual(self.seconds, 190)
        self.assertFalse(self.image.exists())

    def test_retry_still_rejects_a_fold_and_a_truncated_frame(self):
        self.query_times = iter([22, 1, 1, 1, 1])
        self.capture_times = iter([100, 1, 1])
        self.panels = iter([1, 1, 3, 3, 3])
        self.default = 3
        self.image_override = frame(3)[:-1]
        with self.assertRaises(SystemExit):
            self.capture()
        self.assertIn("active display changed", self.stderr.getvalue())
        self.assertIn("did not match the PNG end marker", self.stderr.getvalue())
        self.assertFalse(self.image.exists())

    def test_cold_start_waits_for_a_stable_lit_panel_before_the_first_shot(self):
        # The first query times out. Then the backlight comes on and
        # the simulator switches displays before it settles.
        dark = report(1).replace("activeOn", "inactive")
        self.panels = iter([1, dark, 1, 3])
        self.default = 3
        self.query_times = iter([100, 28, 2, 2])
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.capture(wait=True)
        self.assertIn("active display 3", out.getvalue())
        self.assertIn("backlight is not on (inactive)", self.stderr.getvalue())
        self.assertIn("active display changed", self.stderr.getvalue())
        self.assertGreater(self.seconds, 80)
        self.assertLess(self.seconds, 120)
        self.assertFalse(self.image.exists())
        self.assertEqual(self.frames, [])
        self.capture()
        self.assertEqual(self.frames, [3])
        self.assertEqual(self.image.read_bytes(), frame(3))

    def test_fold_while_capturing_discards_first_frame(self):
        self.panels = iter([1, 3])
        self.default = 3
        self.capture()
        self.assertEqual(self.frames, [1, 3])
        self.assertEqual(self.image.read_bytes(), frame(3))

    def test_transient_and_incomplete_reports(self):
        self.panels = iter([0, "{", 1, None, 3])
        self.default = 3
        self.capture()
        self.assertEqual(self.frames, [1, 3])
        self.assertEqual(self.image.read_bytes(), frame(3))

    def test_inner_never_accepts_outer(self):
        with self.assertRaisesRegex(SystemExit, "outer display is still active"):
            self.capture(inner=True)
        self.assertEqual(self.frames, [])
        self.assertFalse(self.image.exists())

    def test_inner_waits_for_larger_panel(self):
        self.panels = iter([1, 1])
        self.default = 3
        self.capture(inner=True)
        self.assertEqual(self.frames, [3])
        self.assertEqual(self.image.read_bytes(), frame(3))

    def test_missing_truncated_and_wrong_frames_retry_both_checks(self):
        self.overrides = iter([None, frame(1)[:-1], frame(3)])
        self.panels = iter([1, 1, 1, 1, 1, 1])
        self.default = 3
        self.capture()
        self.assertEqual(self.frames, [1, 1, 1, 3])
        self.assertEqual(self.image.read_bytes(), frame(3))
        self.assertLess(self.seconds, 80)

    def test_failure_annotation_has_the_stage_without_the_report(self):
        self.default = '{"test":"::notice::fixture"}'
        with patch.dict(os.environ, GITHUB_ACTIONS="true"), self.assertRaises(SystemExit):
            self.capture()
        self.assertIn("::error file=iOS/Scripts/duo.py", self.stderr.getvalue())
        self.assertIn("::before capture: incomplete display report", self.stderr.getvalue())
        self.assertNotIn("fixture", self.stderr.getvalue())
        self.assertRegex(self.stderr.getvalue(), r"attempts: [1-9][0-9]*, elapsed: [0-9.]+s")
        self.assertLessEqual(self.seconds, 80)

    def test_wrong_or_truncated_frame_is_rejected(self):
        for image in (frame(3), frame(1)[:18], frame(1)[:-1]):
            with self.subTest(image=image):
                self.seconds = 0
                self.image_override = image
                with self.assertRaisesRegex(SystemExit, "did not match"):
                    self.capture()
                self.assertFalse(self.image.exists())
                self.assertLessEqual(self.seconds, 80)

    def test_late_confirmation_after_a_slow_spawn_cannot_publish(self):
        # Process startup can fall outside subprocess.run's own timeout.
        self.start_times = iter([0, 0, 78])
        with self.assertRaisesRegex(SystemExit, "confirming display"):
            self.capture()
        self.assertFalse(self.image.exists())

    def test_frame_validation_must_finish_within_the_budget(self):
        verify = duo.check_frame

        def slow_read(*args):
            verify(*args)
            self.advance(0.2)

        # Both display queries and the capture finish in 79.9 seconds.
        self.query_time, self.capture_time = 35, 9.9
        with patch.object(duo, "check_frame", slow_read), self.assertRaisesRegex(
                SystemExit, "checking screenshot: validation finished after the deadline"):
            self.capture()
        self.assertFalse(self.image.exists())

    def test_wait_for_inner_display_has_its_own_validation_deadline(self):
        read = duo.panel
        self.default = 3
        self.query_time = 49.7

        def slow_report(*args):
            self.advance(delay)
            return read(*args)

        # Two queries, two reads and the half-second wait take 119.9 or 120.1s.
        with patch.object(duo, "panel", slow_report), contextlib.redirect_stdout(io.StringIO()) as out:
            delay = 10
            self.capture(inner=True, wait=True)
            self.assertIn("inner display 3 active", out.getvalue())
            delay = 10.1
            self.seconds = 0
            with self.assertRaisesRegex(SystemExit, "confirming display: validation finished after the deadline"):
                self.capture(inner=True, wait=True)
        self.assertEqual(self.frames, [])

    def test_slow_confirmation_cannot_publish_or_extend_deadline(self):
        self.query_time, self.capture_time = 20, 50
        with self.assertRaisesRegex(SystemExit, "confirming display: devicectl timed out"):
            self.capture()
        self.assertEqual(self.seconds, 80)
        self.assertFalse(self.image.exists())


if __name__ == "__main__":
    unittest.main()
