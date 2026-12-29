#!/usr/bin/env python3
"""Test publishing against a registry kept in a file. Needs Bash and jq."""

from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

SCRIPTS = Path(__file__).resolve().parent
IMAGES = ("sync", "drive", "sync-host")
OLD, CURRENT, NEW, HEAD = (digit * 40 for digit in "1234")


class Publish(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.registry = self.dir / "registry.json"
        self.save({"tags": {}, "blobs": {}, "local": {}, "calls": [], "outage": False,
                   "history": [OLD, CURRENT, NEW, HEAD]})
        for directory in ("bin", "images"):
            (self.dir / directory).mkdir()
        for tool in ("docker", "gh", "sleep"):
            path = self.dir / "bin" / tool
            path.write_text(f'#!/bin/sh\nexec "{sys.executable}" -IS "{SCRIPTS}/fake_registry.py" "$0" "$@"\n')
            path.chmod(0o755)
        for name in ("publish.sh", "promote.sh", "registry.sh"):
            shutil.copy(SCRIPTS / name, self.dir / "images")
        check = self.dir / "images/check.sh"
        check.write_text('#!/bin/sh\ntest -n "$SYNC_API_IMAGE$DRIVE_WEB_IMAGE$SYNC_HOST_IMAGE"\n')
        check.chmod(0o755)

    def load(self):
        return json.loads(self.registry.read_text())

    def save(self, state):
        self.registry.write_text(json.dumps(state))

    def change(self, **values):
        self.save(self.load() | values)

    def script(self, name, commit, run, ref="refs/heads/main", works=True):
        dist = self.dir / f"dist-{run}"
        env = {
            "PATH": f"{self.dir / 'bin'}:{os.environ['PATH']}", "REGISTRY": str(self.registry),
            "GITHUB_REPOSITORY": "Owner/repo", "GITHUB_REPOSITORY_OWNER": "Owner",
            "GITHUB_SHA": commit, "GITHUB_REF": ref, "GITHUB_REF_NAME": ref.rpartition("/")[2],
            "GITHUB_RUN_ID": str(run), "GITHUB_RUN_ATTEMPT": "1",
            "GITHUB_OUTPUT": str(dist / "output"), "GITHUB_STEP_SUMMARY": str(dist / "summary"),
        }
        result = subprocess.run([self.dir / "images" / name], cwd=dist, env=env, text=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.assertEqual(result.returncode == 0, works, result.stdout)
        return result.stdout

    def publish(self, commit, run, **options):
        dist = self.dir / f"dist-{run}"
        dist.mkdir()
        for image in IMAGES:
            for arch in ("amd64", "arm64"):
                blob = {"image": image, "arch": arch, "revision": commit, "run": run}
                (dist / f"{image}-{arch}.tar.gz").write_text(json.dumps(blob))
        self.script("publish.sh", commit, run, **options)

    def release(self, commit, run, **options):
        self.publish(commit, run, **options)
        return self.script("promote.sh", commit, run, **options)

    def tagged(self, tag, image="sync"):
        """Return the run that built the image behind a public tag."""
        state = self.load()
        key = state["tags"].get(f"ghcr.io/owner/{image}:{tag}")
        if key is None:
            return None
        runs = {state["blobs"][child]["run"] for child in state["blobs"][key]["manifests"]}
        self.assertEqual(len(runs), 1)
        return runs.pop()

    def assert_tags(self, **expected):
        for image in IMAGES:
            self.assertEqual({tag: self.tagged(tag, image) for tag in expected}, expected)

    def test_public_tags_wait_for_promotion(self):
        self.publish(HEAD, 1)
        tags = {ref.rpartition(":")[2] for ref in self.load()["tags"]}
        self.assertEqual(tags, {"build-1-1", "build-1-1-amd64", "build-1-1-arm64"})
        self.script("promote.sh", HEAD, 1)
        self.assert_tags(**{"main": 1, "latest": 1, f"sha-{HEAD}": 1})

    def test_simultaneous_builds_of_one_commit_stay_separate(self):
        self.publish(HEAD, 1)
        self.release(HEAD, 2, ref="refs/tags/v1.2.3")
        self.script("promote.sh", HEAD, 1)
        self.assert_tags(**{"main": 1, "latest": 1, "v1.2.3": 2})
        # The signed manifest of each run still names that run's own images.
        blobs = self.load()["blobs"]
        for run in (1, 2):
            pins = (self.dir / f"dist-{run}/images.txt").read_text().split()
            self.assertEqual([pin.partition("@")[0] for pin in pins],
                             [f"ghcr.io/owner/{image}" for image in IMAGES])
            for pin in pins:
                for child in blobs[pin.partition("@")[2]]["manifests"]:
                    self.assertEqual(blobs[child]["run"], run)

    def test_retried_comparison_does_not_include_a_previous_error(self):
        self.release(OLD, 1)
        self.change(fail_comparison_once=True)
        self.release(NEW, 2)
        self.assertNotIn("fail_comparison_once", self.load())
        self.assert_tags(main=2, latest=2)

    def test_older_commits_keep_the_newer_tags(self):
        self.publish(OLD, 1)
        self.release(CURRENT, 2)
        output = self.script("promote.sh", OLD, 1)
        self.assertIn("Kept main latest on newer images", output)
        self.assert_tags(**{"main": 2, "latest": 2, f"sha-{OLD}": 1})
        # Main has moved on, but this commit is still newer than the tags.
        self.release(NEW, 3)
        self.assert_tags(**{"main": 3, "latest": 3, f"sha-{NEW}": 3})

    def test_one_newer_image_keeps_every_tag(self):
        self.release(CURRENT, 1)
        self.publish(NEW, 2)
        state = self.load()
        staged = state["tags"]["ghcr.io/owner/sync-host:build-2-1"]
        state["tags"]["ghcr.io/owner/sync-host:main"] = staged
        self.save(state)
        self.release(CURRENT, 3)
        self.assertEqual(self.tagged("main", "sync"), 1)
        self.assertEqual(self.tagged("main", "sync-host"), 2)
        # Repeating the interrupted promotion moves the remaining tags.
        self.script("promote.sh", NEW, 2)
        self.assert_tags(main=2, latest=2)

    def test_a_registry_outage_stops_before_any_tag_moves(self):
        self.release(CURRENT, 1)
        self.publish(NEW, 2)
        self.change(outage=True)
        self.script("promote.sh", NEW, 2, works=False)
        self.change(outage=False)
        self.assert_tags(**{"main": 1, "latest": 1, f"sha-{NEW}": None})

    def test_version_tags_leave_main_alone(self):
        self.release(HEAD, 1)
        self.release(OLD, 2, ref="refs/tags/v1.2.3-rc.1")
        self.assert_tags(**{"main": 1, "latest": 1, "v1.2.3-rc.1": 2})

    def test_a_published_release_keeps_its_tags(self):
        ref = "refs/tags/v1.2.3"
        self.release(OLD, 1, ref=ref)
        self.change(releases=["v1.0.0", "v1.2.3", "v1.2.4"])
        self.publish(OLD, 2, ref=ref)
        output = self.script("promote.sh", OLD, 2, ref=ref, works=False)
        self.assertIn("already published", output)
        self.assert_tags(**{"v1.2.3": 1, f"sha-{OLD}": 1})

    def test_other_refs_never_reach_the_registry(self):
        for run, ref in enumerate(("refs/heads/topic", "refs/tags/v1", "refs/pull/1/merge"), 1):
            with self.subTest(ref):
                self.publish(HEAD, run, ref=ref, works=False)
                self.assertEqual(self.load()["calls"], [])


def main():
    # Each case has its own registry and spends its time in subprocesses.
    names = sys.argv[1:] or unittest.defaultTestLoader.getTestCaseNames(Publish)
    with ThreadPoolExecutor(4) as pool:
        results = list(pool.map(lambda name: unittest.TextTestRunner().run(Publish(name)), names))
    sys.exit(not all(result.wasSuccessful() for result in results))


if __name__ == "__main__":
    main()
