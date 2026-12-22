"""Verify a complete render, then write a chapter guide next to the MP4."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
from itertools import groupby
from pathlib import Path

import numpy as np
from finish import CHAPTER_LENGTHS, FPS, H, W, clock

# Guide links are relative to docs/impl/drive/, the publication directory.
GUIDES = [
    (
        "Start a server, save the recovery key and explore the sample files.",
        "../../../README.md#start-the-demo",
    ),
    (
        "Upload directories, preview media, restore versions and retry interrupted transfers.",
        "../drive.md",
    ),
    (
        "Pair devices, sign a checkpoint, restore a backup and rescue an unsaved draft.",
        "../../../drive/INSTALL.md",
    ),
    ("Pin a folder, edit offline and verify an encrypted index on a second device.", "../offline.md"),
    ("Format, tag, restore and merge rich text edited in two offline browsers.", "../documents.md"),
    (
        "Compare read-only links and named invitations. Change roles and revoke access.",
        "../drive.md#sharing-and-deletion",
    ),
    ("Delegate scoped access, inspect signed changes and remove a grant.", "../machines.md"),
    (
        "Replay a shared mosaic from the log and fetch a binary object by manifest ID.",
        "../developer-tools.md",
    ),
    (
        "Merge counters, sets and text, then query the result with SQL.",
        "../sqlite.md#try-it-before-changing-your-app",
    ),
    ("Build a SQLite database, import a snapshot and preview a migration.", "../sqlite.md"),
    (
        "Repair hidden rows, reconcile competing inserts and key moves, and inspect history.",
        "../sqlite.md#4-reconcile-conflicts-without-losing-rows",
    ),
    (
        "Pin a database, share current rows without history and recover private drafts.",
        "../sqlite.md#6-share-schemas-and-current-rows-separately",
    ),
    (
        "Read the SQLite, typed metadata, file view, reducer and document examples.",
        "../sqlite-example.md",
    ),
    (
        "Run real clients against a disposable server and inspect the per-route results.",
        "../api-coverage.md",
    ),
    (
        "Check protocol behavior, recover after log pruning and measure database and tree storage.",
        "../drive-storage.md",
    ),
]


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def seconds(stamp: str) -> float:
    h, m, s = stamp.replace(",", ".").split(":")
    return 3600 * int(h) + 60 * int(m) + float(s)


def verify_captions(base: Path, scenes: list[dict]) -> int:
    blocks = base.with_suffix(".srt").read_text().strip().split("\n\n")
    last_end = 0.0
    it = iter(enumerate(blocks, 1))
    for scene in scenes:
        for line in re.split(r"(?<=[.!?])\s+", scene["voice"]):
            i, block = next(it)
            number, timecode, *text = block.splitlines()
            start, end = map(seconds, timecode.split(" --> "))
            require(int(number) == i and last_end <= start < end, f"Caption timing at cue {i}")
            require(
                scene["time"] <= start and end <= scene["time"] + scene["duration"], f"Misplaced cue {i}"
            )
            require(" ".join(text) == line, f"Wrong caption at cue {i}")
            last_end = end
    require(next(it, None) is None, "Extra captions after final scene")
    return len(blocks)


def inspect_frames(path: Path, scenes: list[dict]) -> None:
    # A valid MP4 can still lose a camera or the entire chrome if FFmpeg
    # resets the overlay graph at a mid-capture pixel density change.
    # Inspect the static word mark and each panel, excluding captions.
    width, height = W // 5, H // 5
    args = [
        "ffmpeg",
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-i",
        path,
        "-map",
        "0:v:0",
        "-vf",
        f"scale={width}:{height}:flags=area,format=gray",
        "-pix_fmt",
        "gray",
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "pipe:1",
        "-map",
        "0:a:0",
        "-f",
        "null",
        "-",
    ]
    count = 0
    with subprocess.Popen(args, stdout=subprocess.PIPE) as decoder:
        assert decoder.stdout is not None
        try:
            for scene in scenes:
                name = scene["scene"]
                layout = json.loads(Path("scenes", name, "layout.json").read_text())
                panels = []
                for box in layout:
                    x, y, w, h = (box[k] for k in ("x", "y", "w", "h"))
                    panels.append(
                        (
                            slice((y + 10) // 5, (y + h - 10) // 5),
                            slice((x + 10) // 5, (x + w - 10) // 5),
                        )
                    )
                for frame in range(round(scene["duration"] * FPS)):
                    data = decoder.stdout.read(width * height)
                    where = f"{name} frame {frame} at {count / FPS:.2f}s"
                    require(len(data) == width * height, "Incomplete decode at " + where)
                    image = np.frombuffer(data, np.uint8).reshape((height, width))
                    require(image[3:14, 13:57].max() > 120, "Missing chapter heading at " + where)
                    for i, panel in enumerate(panels, 1):
                        require(np.ptp(image[panel]) > 50, f"Missing panel {i} at {where}")
                    count += 1
            require(not decoder.stdout.read(1), "Unexpected frames after final scene")
            require(decoder.wait() == 0, "Media decode failed")
        finally:
            if decoder.poll() is None:
                decoder.terminate()
    print(f"Decoded both tracks and checked the layout of {count:,} video frames.")


def verify_video(base: Path, scenes: list[dict], chapters: list[list[dict]]) -> float:
    path = base.with_suffix(".mp4")
    meta = json.loads(
        subprocess.check_output(
            [
                "ffprobe",
                "-v",
                "error",
                "-of",
                "json",
                "-show_chapters",
                "-show_streams",
                "-show_format",
                path,
            ]
        )
    )
    (video,) = [s for s in meta["streams"] if s["codec_type"] == "video"]
    (audio,) = [s for s in meta["streams"] if s["codec_type"] == "audio"]
    require((video["codec_name"], video["pix_fmt"]) == ("h264", "yuv420p"), "Unexpected video format")
    require(
        (video["width"], video["height"], video["avg_frame_rate"]) == (W, H, f"{FPS}/1"),
        "Video dimensions or rate",
    )
    require(
        audio["codec_name"] == "aac" and audio["sample_rate"] == "48000", "Unexpected narration format"
    )
    frames = 0
    for scene in scenes:
        require(abs(frames / FPS - scene["time"]) < 0.001, "Timeline gap at " + scene["scene"])
        frames += round(scene["duration"] * FPS)
    length = frames / FPS
    require(int(video["nb_frames"]) == frames, "Frame count differs from timeline")
    for track in (video, audio, meta["format"]):
        require(
            abs(float(track["duration"]) - length) < 1 / FPS,
            "A track differs from the edit by a frame or more",
        )
    for n, (group, ch) in enumerate(zip(chapters, meta["chapters"], strict=True), 1):
        require(
            len(group) == CHAPTER_LENGTHS[base.name][n - 1], f"Unexpected scene count in chapter {n}"
        )
        require(ch["tags"]["title"] == f"{n:02d}  " + group[0]["chapter"], f"Chapter label {n}")
        require(abs(float(ch["start_time"]) - group[0]["time"]) < 0.001, f"Chapter start {n}")
        require(
            abs(float(ch["end_time"]) - group[-1]["time"] - group[-1]["duration"]) < 0.001,
            f"Chapter end {n}",
        )
    inspect_frames(path, scenes)
    return length


def guide(chapters: list[list[dict]], length: float) -> str:
    lines = [
        "# Sync and Drive walkthrough",
        "",
        (
            f"[Watch the {clock(length, 'chapter')} video](full-demo.mp4) · [English subtitles](full-demo.srt) · "
            "[Start Drive](../../../README.md#start-the-demo) · [Recreate the recording](../../../drive/demo/README.md)"
        ),
        "",
        (
            "The MP4 has chapter markers, English narration and visible captions. "
            "Use the times below in players that hide the chapter menu. "
            "The chapter links jump to a searchable transcript. The guide links open the implementation notes."
        ),
        "",
        "| Start | Chapter | What to watch for | Guide |",
        "| --- | --- | --- | --- |",
    ]
    for n, (group, (about, url)) in enumerate(zip(chapters, GUIDES, strict=True), 1):
        first = group[0]
        anchor = re.sub(r"[^\w -]", "", first["chapter"].lower()).replace(" ", "-")
        lines.append(
            f"| {first['at']} | [{n:02d} {first['chapter']}](#{n:02d}-{anchor}) | {about} | [Read]({url}) |"
        )
    lines += [
        "",
        "## Continue with the music database",
        "",
        (
            "The [short companion video](music-demo.mp4) continues the Rust example from chapter 13. "
            "[Download the sample](../../../drive/tests/data/Music.sqlite), open it in two browser profiles "
            "on one account and [run the offline updates](../sqlite-example.md#continue-in-drive). "
            "The SQLite command line verifies the export. [English captions](music-demo.srt) are available."
        ),
        "",
        "## How the demo was made",
        "",
        (
            "The recording uses disposable accounts, generated files and isolated browser profiles. "
            "Laptop, tablet and phone labels describe different viewports. Credentials and private links are masked. "
            "The camera adjusts timing to keep the narration and actions together."
        ),
        "",
        (
            "The [recovery scenarios](../../../drive/demo/recovery.demo.ts) hold or interrupt requests, "
            "supply a private browser file destination, inject an expired session response and signal a worker error. "
            "The app handles the failures. The tests verify the downloads and the recovered draft."
        ),
        "",
        (
            "The terminal scenes present excerpts from Rust source and the output of actual commands. "
            "The [protocol run](../api-coverage.md) uses a test identity issuer, a local mailbox and a temporary server. "
            "The [million-node measurement](../drive-storage.md) runs during recording. "
            "The billion-node breakdown uses [saved benchmark data](../benchmarks/drive-compact.json)."
        ),
        "",
        (
            "Use test data. A browser trusts the host that delivers its code. "
            "See [what was verified](../drive-verification.md) and [SQLite limits](../sqlite.md#8-budget-for-the-device)."
        ),
    ]
    for n, group in enumerate(chapters, 1):
        lines.extend(
            [
                "",
                f"## {n:02d} {group[0]['chapter']}",
                "",
                "| Start | Feature | Narration |",
                "| --- | --- | --- |",
            ]
        )
        for scene in group:
            text = scene["voice"].replace("|", r"\|")
            lines.append(f"| {scene['at']} | {scene['topic']} | {text} |")
    return "\n".join(lines) + "\n"


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--name", choices=CHAPTER_LENGTHS, default="full-demo")
    base = Path("edit", parser.parse_args().name)
    scenes = json.loads(base.with_suffix(".json").read_text())
    chapters = [list(group) for _, group in groupby(scenes, key=lambda s: s["chapter"])]
    require(len(chapters) == len(CHAPTER_LENGTHS[base.name]), "Incomplete chapter list")
    cues = verify_captions(base, scenes)
    length = verify_video(base, scenes, chapters)
    if base.name == "full-demo":
        base.with_suffix(".md").write_text(guide(chapters, length))
    print(
        f"Verified {clock(length, 'chapter')} across {len(chapters)} chapter{'s' if len(chapters) != 1 else ''}, {len(scenes)} scenes and {cues} captions."
    )
