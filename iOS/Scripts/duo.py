"""Select and verify the active screen of the disposable iPhone Duo."""

import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time
import uuid


def panel(report, inner):
    """Return (display ID, pixel sizes) or None during boot and transitions."""
    if report["info"]["outcome"] != "success":
        return None
    displays = [d for d in report["result"]["displays"] if "integrated" in d["type"]]
    if len(displays) != 2 or any(not isinstance(d.get("active"), bool) for d in displays):
        return None
    live = [d for d in displays if d["active"]]
    if len(live) != 1 or live[0].get("backlightState") != "activeOn":
        return None
    # Both backlights can be on at launch. Only the active display has content.
    screen = live[0]
    size = tuple(sorted(screen["nativeSize"]))
    other = next(d for d in displays if not d["active"])
    if inner and size[0] <= min(other["nativeSize"]):
        return None
    return screen["displayId"], size


def xcrun(deadline, *args):
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return False
    try:
        subprocess.run(["xcrun", *args], check=True, timeout=min(10, remaining),
                       stdout=subprocess.DEVNULL)
        return True
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
        return False


def check(udid, report, inner, deadline):
    # A brief disconnect can leave a failed or stale report during a fold.
    # The caller retries within the same deadline, including after capture.
    report.unlink(missing_ok=True)
    if not xcrun(deadline, "devicectl", "--timeout", "5", "device", "info", "displays",
                  "--device", udid, "--json-output", str(report)):
        return None
    return panel(json.loads(report.read_bytes()), inner)


def run(udid, inner, output):
    wait = output is None
    deadline = time.monotonic() + (120 if wait else 20)
    with tempfile.TemporaryDirectory(dir=None if wait else output.parent) as directory:
        report = Path(directory) / "displays.json"
        shot = Path(directory) / "frame.png"
        while time.monotonic() < deadline:
            before = check(udid, report, inner, deadline)
            if before is None:
                time.sleep(0.35)
                continue
            display, size = before
            if wait:
                time.sleep(0.5)
            else:
                # simctl can succeed with a black frame from an inactive screen.
                shot.unlink(missing_ok=True)
                if not xcrun(deadline, "simctl", "io", udid, "screenshot",
                             f"--display={display}", "--type=png", str(shot)):
                    time.sleep(0.35)
                    continue
            if check(udid, report, inner, deadline) != before:
                continue
            if wait:
                print(f"Duo inner display {display} active at {size[0]} × {size[1]}")
            else:
                with shot.open("rb") as stream:
                    header = stream.read(24)
                if (header[:8] != b"\x89PNG\r\n\x1a\n" or header[12:16] != b"IHDR"
                        or tuple(sorted(struct.unpack(">II", header[16:]))) != size):
                    sys.exit("The Duo screenshot did not match the active display")
                shot.replace(output)
            return
    sys.exit("Timed out waiting for the Duo's " + ("inner" if inner else "active") + " display")


if __name__ == "__main__":
    target = str(uuid.UUID(os.environ["DRIVE_SIMULATOR"])).upper()
    wait_inner = sys.argv[1] == "--wait-inner"
    run(target, wait_inner or os.environ["DRIVE_PHONE"] == "duo-inner",
        None if wait_inner else Path(sys.argv[1]))
