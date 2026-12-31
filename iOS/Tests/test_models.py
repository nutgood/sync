"""Check which simulators CI selects, without Xcode or a simulator."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

BASH = "/bin/bash" if Path("/bin/bash").is_file() else "bash"
SCRIPT = Path(__file__).resolve().parents[1] / "Scripts" / "models.sh"
PHONE = "iOS-27-2"
DUO = "iOS-27-2-iPhone19-4"


def select(text, *model):
    with tempfile.TemporaryDirectory() as folder:
        runtimes = Path(folder) / "runtimes.json"
        runtimes.write_text(text)
        return subprocess.run([BASH, SCRIPT, runtimes, *model], capture_output=True, text=True,
                              env={"PATH": os.environ["PATH"]})


def installed(**runtimes):
    names = {"phone": PHONE, "duo": DUO, "old": "iOS-26-0"}
    return json.dumps({"runtimes": [
        {"identifier": "com.apple.CoreSimulator.SimRuntime." + names[name], "isAvailable": available}
        for name, available in runtimes.items()
    ]})


class Selection(unittest.TestCase):
    def test_every_available_model_runs(self):
        result = select(installed(old=True, phone=True, duo=True))
        self.assertEqual((result.returncode, result.stdout.split()), (0, ["duo", "iphone", "tablet"]))
        self.assertEqual(result.stderr, "")

    def test_a_missing_duo_is_a_warning(self):
        for runtimes in [installed(phone=True), installed(phone=True, duo=False)]:
            result = select(runtimes)
            self.assertEqual((result.returncode, result.stdout.split()), (0, ["iphone", "tablet"]))
            self.assertIn("::warning::Skipped duo", result.stderr)

    def test_newest_runtime_for_each_device(self):
        prefix = "com.apple.CoreSimulator.SimRuntime."
        available = [
            PHONE, DUO, "iOS-27-3-iPhone19-4", "iOS-27-9", "iOS-27-10", "iOS-27-10-1",
            "iOS-27-9-7", "iOS-26-20", "iOS-28-0", "iOS-27-11-iPhone20-4", "tvOS-27-90",
        ]
        rows = [{"identifier": prefix + name, "isAvailable": True} for name in available]
        rows.append({"identifier": prefix + "iOS-27-11", "isAvailable": False})
        data = json.dumps({"runtimes": rows})
        for model in ("iphone", "tablet", "duo", "duo-inner"):
            result = select(data, model)
            expected = "iOS-27-3-iPhone19-4" if model.startswith("duo") else "iOS-27-10-1"
            self.assertEqual((result.returncode, result.stdout.strip()), (0, prefix + expected))

    def test_never_substitute_an_incompatible_runtime(self):
        for data, model in [(installed(duo=True), "iphone"), (installed(phone=True), "duo"),
                            (installed(phone=True), "duo-inner"), (installed(phone=True), "wrong")]:
            result = select(data, model)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")

    def test_no_iphone_fails(self):
        for runtimes in [installed(), installed(duo=True), installed(phone=False), installed(old=True), "", "{}"]:
            result = select(runtimes)
            self.assertNotEqual(result.returncode, 0, runtimes)
            self.assertNotIn("iphone", result.stdout)


class Devices(unittest.TestCase):
    """Use the real runner with disposable stand-ins for Cargo and simctl."""

    def run_models(self, problem, selection="all"):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            ios = root / "iOS"
            (ios / "Scripts").mkdir(parents=True)
            shutil.copy(SCRIPT.parents[1] / "test.sh", ios)

            def stub(name, commands):
                tool = root / name
                tool.write_text("#!/usr/bin/env bash\nset -eu\n" + commands)
                tool.chmod(0o700)

            stub("iOS/Scripts/models.sh", SCRIPT.read_text())
            stub("iOS/build.sh", """
echo build >> events
if [[ "$PROBLEM" == build ]]; then exit 23; fi
""")
            stub("uuidgen", "echo test")
            stub("python3", """
[[ "$1" == -B && "$2" == iOS/Scripts/duo.py ]] || exit 22
case "$3" in
    --wait-inner) echo "open $DRIVE_PHONE" >> events ;;
    --app-data)
        [[ "$4" == org.fsync.drive.ios && "$DRIVE_PHONE" == duo ]] || exit 21
        echo "locate $DRIVE_PHONE" >> events
        data="$PWD/$DRIVE_SIMULATOR/data/Containers/Data/Application/private-simulator-path"
        mkdir -p "$data"
        echo "$data"
        if [[ "$PROBLEM" == lookup ]]; then exit 23; fi ;;
    *) exit 24 ;;
esac
""")
            stub("cargo", """echo '{"target":{"name":"drive_desktop"},"profile":{"test":true},"executable":"./fixture"}'""")
            stub("fixture", """
if [[ "$4" == --list ]]; then
    echo "$3: test"
else
    echo "test $DRIVE_PHONE" >> events
    if [[ "$DRIVE_PHONE" == duo ]]; then
        [[ "$DRIVE_DUO_APP_DATA" == "$PWD/$DRIVE_SIMULATOR/data/Containers/Data/Application/private-simulator-path" ]] || exit 28
        case "$PROBLEM" in
            duo) exit 17 ;;
            crash) exit 134 ;;
            stopped) exit 130 ;;
        esac
    fi
fi
""")
            stub("xcrun", """
case "$2 $3" in
    'list runtimes') echo "$RUNTIMES" ;;
    'list devicetypes') echo 'iPad mini (A17 Pro) (com.apple.CoreSimulator.SimDeviceType.iPad-mini-A17-Pro)' ;;
    'create '*) echo 57A23DDE-B1AA-4F3F-BC96-427D36622A34 ;;
    'boot '*) if [[ "$PROBLEM" == boot && "$DRIVE_PHONE" == duo ]]; then exit 149; fi ;;
    'shutdown '*)
        echo "$2 $DRIVE_PHONE" >> events
        if [[ "$PROBLEM" == prepare && "$DRIVE_PHONE" == duo && ! -e tried ]]; then
            touch tried
            exit 16
        fi ;;
    'install '*|'delete '*) echo "$2 $DRIVE_PHONE" >> events ;;
    'bootstatus '*|'macosx swift') ;;
    *) exit 19 ;;
esac
""")
            result = subprocess.run(
                [BASH, ios / "test.sh", selection], capture_output=True, text=True, timeout=20,
                env={"PATH": str(root) + os.pathsep + os.environ["PATH"],
                     "RUNTIMES": installed(phone=True, duo=True), "PROBLEM": problem, "GITHUB_ACTIONS": "true",
                     "GITHUB_STEP_SUMMARY": str(root / "summary")},
            )
            self.assertTrue((root / "events").exists(), result.stderr)
            summary = root / "summary"
            return result, (root / "events").read_text().splitlines(), summary.read_text() if summary.exists() else ""

    def test_manual_duo_keeps_the_selected_posture(self):
        result, events, _ = self.run_models("none", "duo-inner")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(events, ["build", "install duo-inner", "open duo-inner",
                                  "test duo-inner", "shutdown duo-inner", "delete duo-inner"])

    def test_build_failure_and_interrupt_stop_the_run(self):
        for problem, status in [("build", 23), ("stopped", 130)]:
            with self.subTest(problem=problem):
                result, events, summary = self.run_models(problem)
                self.assertEqual(result.returncode, status, result.stderr)
                expected = ["build"]
                if problem == "stopped":
                    expected.extend(["install duo", "locate duo", "shutdown duo", "test duo", "shutdown duo", "delete duo"])
                self.assertEqual(events, expected)
                self.assertNotIn("Passed", summary)

    def test_later_devices_run_after_a_failure_without_hiding_it(self):
        for problem, status in [("duo", 17), ("boot", 149), ("lookup", 23), ("prepare", 16), ("crash", 134), ("none", 0)]:
            with self.subTest(problem=problem):
                result, events, summary = self.run_models(problem)
                self.assertEqual(result.returncode, status, result.stderr)
                expected = ["build"]
                for model in ("duo", "iphone", "tablet"):
                    if model != "duo" or problem != "boot":
                        expected.append("install " + model)
                    if model == "duo" and problem != "boot":
                        expected.append("locate duo")
                        if problem != "lookup":
                            expected.append("shutdown duo")
                    if model != "duo" or problem not in ("boot", "lookup", "prepare"):
                        expected.append("test " + model)
                    expected.extend(["shutdown " + model, "delete " + model])
                    passed = model != "duo" or problem == "none"
                    self.assertEqual(f"Passed {model} on" in summary, passed, summary)
                    self.assertEqual(f"Failed {model}" in summary, not passed, summary)
                self.assertEqual(events, expected)
                self.assertNotIn("private-simulator-path", result.stdout + result.stderr + summary)
                self.assertEqual("::duo - locate app data" in result.stderr, problem == "lookup")


if __name__ == "__main__":
    unittest.main()
