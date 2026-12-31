"""Wait for Drive and verify the active screen of the disposable iPhone Duo."""

import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time
import uuid


CAPTURE_SECONDS = 80


class Retry(Exception):
    """The simulator is still starting up or its display changed."""


class ScreenshotTimeout(Retry):
    """The host stopped waiting for simctl to write a frame."""


def panel(report, inner):
    """Only a single active, lit integrated display is safe to capture."""
    if report["info"]["outcome"] != "success":
        raise Retry("devicectl reported a failed display query")
    displays = [d for d in report["result"]["displays"] if "integrated" in d["type"]]
    if len(displays) != 2 or any(not isinstance(d.get("active"), bool) for d in displays):
        raise Retry("expected two integrated displays with active flags")
    live = [d for d in displays if d["active"]]
    if len(live) != 1:
        raise Retry("expected one active display")
    light = live[0].get("backlightState")
    if light != "activeOn":
        state = light if light in ("off", "unknown", "activeOff", "inactive") else "unavailable"
        raise Retry(f"the active display's backlight is not on ({state})")
    # Both backlights can be on at launch. Only the active display has content.
    screen = live[0]
    size = tuple(sorted(screen["nativeSize"]))
    other = next(d for d in displays if not d["active"])
    if inner and size[0] <= min(other["nativeSize"]):
        raise Retry("the outer display is still active")
    return screen["displayId"], size


def xcrun(deadline, *args, read_path=False):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise Retry(f"no time left for {args[0]}")
    # On hosted Macs even a display query can take over 30s. Charge
    # each command to the deadline for the whole operation.
    limit = min(55, remaining)
    try:
        result = subprocess.run(["xcrun", *args], check=True, timeout=limit,
                                stdout=subprocess.PIPE if read_path else subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL if read_path else None)
        # The subprocess timeout can exclude time spent creating the process.
        if time.monotonic() > deadline:
            raise Retry(f"{args[0]} finished after the deadline")
        if read_path:
            return os.fsdecode(result.stdout).rstrip("\n")
    except subprocess.CalledProcessError as error:
        raise Retry(f"{args[0]} exited with {error.returncode}") from error
    except subprocess.TimeoutExpired as error:
        failure = ScreenshotTimeout if args[:2] == ("simctl", "io") else Retry
        raise failure(f"{args[0]} timed out after {limit:.1f}s") from error


def app_data(udid, bundle):
    # bootstatus can exit successfully before the installed app's data
    # container is available. Retry only this lookup, never the launch.
    start = time.monotonic()
    deadline = start + 120
    attempts = 0
    first = None
    last = "no time left"
    while deadline - time.monotonic() >= 1:
        attempts += 1
        try:
            return xcrun(deadline, "simctl", "get_app_container", udid, bundle,
                         "data", read_path=True)
        except Retry as error:
            last = str(error)
            if first is None:
                first = last
            time.sleep(min(1, max(0, deadline - time.monotonic())))
    detail = last if not first or first == last else f"{first}, last attempt: {last}"
    sys.exit(f"Timed out locating the Duo app data container ({detail}, "
             f"attempts: {attempts}, elapsed: {time.monotonic() - start:.1f}s)")


def check(udid, report, inner, deadline):
    # A brief disconnect can leave a failed or stale report during a fold.
    # The caller retries within the same deadline, including after capture.
    report.unlink(missing_ok=True)
    xcrun(deadline, "devicectl", "--timeout", "50", "device", "info", "displays",
          "--device", udid, "--json-output", str(report))
    try:
        return panel(json.loads(report.read_bytes()), inner)
    except (FileNotFoundError, ValueError, KeyError, TypeError, IndexError) as error:
        raise Retry(f"incomplete display report ({type(error).__name__})") from error


def check_frame(shot, size):
    # simctl can exit before a usable PNG reaches disk. Check both ends
    # of the file, including frames cut short after a valid size header.
    try:
        with shot.open("rb") as stream:
            header = stream.read(24)
            if (len(header) != 24 or header[:16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"
                    or tuple(sorted(struct.unpack(">II", header[16:]))) != size):
                raise Retry("screenshot did not match the active display")
            stream.seek(-12, os.SEEK_END)
            if stream.read(12) != b"\0\0\0\0IEND\xae\x42\x60\x82":
                raise Retry("screenshot did not match the PNG end marker")
    except FileNotFoundError as error:
        raise Retry("simctl produced no screenshot") from error


def run(udid, inner, output):
    wait = output is None
    # Simulation.shot allows 210s on Duo, including startup and acknowledgement.
    start = time.monotonic()
    deadline = start + (120 if wait else CAPTURE_SECONDS)
    attempts = 0
    first = last = None
    with tempfile.TemporaryDirectory(dir=None if wait else output.parent) as directory:
        report = Path(directory) / "displays.json"
        shot = Path(directory) / "frame.png"
        # A final sub-second xcrun would only obscure the previous failure.
        while deadline - time.monotonic() >= 1:
            attempts += 1
            try:
                stage = "waiting for display" if wait else "before capture"
                display, size = check(udid, report, inner, deadline)
                if wait:
                    time.sleep(0.5)
                else:
                    # simctl can succeed with a black frame from an inactive screen.
                    stage = "taking screenshot"
                    shot.unlink(missing_ok=True)
                    xcrun(deadline, "simctl", "io", udid, "screenshot",
                          f"--display={display}", "--type=png", str(shot))
                stage = "confirming display"
                if check(udid, report, inner, deadline) != (display, size):
                    raise Retry("active display changed")
                if not wait:
                    stage = "checking screenshot"
                    check_frame(shot, size)
                # Reading the report and PNG can outlast the final xcrun.
                if time.monotonic() > deadline:
                    raise Retry("validation finished after the deadline")
            except Retry as error:
                if isinstance(error, ScreenshotTimeout):
                    # simctl can stall until there's no time to check the panel
                    # again. Reserve one more window from the original start.
                    # A second stall cannot move this deadline any further.
                    deadline = start + 2 * CAPTURE_SECONDS
                    shot = Path(directory) / f"frame-{attempts}.png"
                reason = f"{stage}: {error}"
                if first is None:
                    first = reason
                if reason != last:
                    print(f"Duo {reason}", file=sys.stderr)
                last = reason
                time.sleep(min(0.35, max(0, deadline - time.monotonic())))
                continue
            if wait:
                label = f"inner display {display} active" if inner else f"active display {display}"
                print(f"Duo {label} at {size[0]} × {size[1]}")
            else:
                shot.replace(output)
            return
    # A final retry with little time left may report just a timeout.
    detail = last if first == last else f"{first}, last attempt: {last}"
    detail += f" (attempts: {attempts}, elapsed: {time.monotonic() - start:.1f}s)"
    if os.environ.get("GITHUB_ACTIONS") == "true":
        # Retry messages include only fixed stages, command names,
        # error types and timings, never the report or the app data.
        print(f"::error file=iOS/Scripts/duo.py,title=Duo Simulator::{detail}", file=sys.stderr)
    target = "inner" if inner else "active"
    sys.exit(f"Timed out waiting for the Duo's {target} display ({detail})")


if __name__ == "__main__":
    target = str(uuid.UUID(os.environ["DRIVE_SIMULATOR"])).upper()
    arg = sys.argv[1]
    if arg == "--app-data":
        print(app_data(target, sys.argv[2]))
    else:
        run(target, arg == "--wait-inner" or os.environ["DRIVE_PHONE"] == "duo-inner",
            None if arg in ("--wait-inner", "--wait-active") else Path(arg))
