"""Compose real camera frames, narration and labels with FFmpeg. Run in DRIVE_FILM."""

import argparse
import hashlib
import json
import math
import re
import subprocess
import textwrap
import wave
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
import soundfile as sf

CHAPTER_LENGTHS = {
    "full-demo": [7, 21, 14, 8, 8, 8, 8, 8, 8, 10, 14, 10, 12, 9, 11],
    "music-demo": [9],
    "host-demo": [4, 6, 10, 14, 6],
    "apps-demo": [9],
    "office-demo": [5, 5, 5, 10],
    "scale-demo": [7, 5, 4, 4],
}
FPS = 25
RATE = 24000
SEC = RATE // FPS
W, H = 1920, 1080
ROOT = Path.cwd()
OUTPUT = ROOT / "edit"
OUTPUT.mkdir(exist_ok=True)


def read(path):
    return json.loads(path.read_text())


def run(args, log):
    with log.open("w") as output:
        status = subprocess.run(
            ["ffmpeg", "-loglevel", "error", "-nostdin", "-y", *args],
            stdout=output,
            stderr=output,
            check=False,
        )
    if status.returncode:
        raise RuntimeError(f"Failed to render {log}\n{log.read_text()[-1500:]}")


def clock(t, style="srt"):
    hundredths = style == "ass"
    base = 100 if hundredths else 1000
    seconds, sub = divmod(round(t * base), base)
    h, rest = divmod(seconds, 3600)
    m, s = divmod(rest, 60)
    if hundredths:
        return f"{h}:{m:02d}:{s:02d}.{sub:02d}"
    if style == "chapter":
        return f"{m + h * 60:02d}:{s:02d}"
    return f"{h:02d}:{m:02d}:{s:02d},{sub:03d}"


def sublines(line):
    if len(line) <= 87:
        return line
    options = [
        (abs(i - len(line) * 0.5) - (7 if line[i - 1] in ",." else 0), i)
        for i, c in enumerate(line)
        if c == " "
    ]
    pos = min(options)[1]
    if max(pos, len(line) - pos) > 105:
        raise ValueError("Break up this sentence for readability: " + line)
    return line[:pos] + "\n" + line[pos + 1 :]


def blank_transition(path):
    # Chromium may emit a pure white frame between two different origins.
    # A flat JPEG is small. Decode candidates to distinguish an empty surface
    # from real content such as the sparse layouts on a pairing screen.
    if path.stat().st_size >= 24 * 1024:
        return False
    pixels = subprocess.check_output(
        [
            "ffmpeg", "-nostdin", "-v", "error", "-xerror", "-i", path,
            "-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "gray", "pipe:1",
        ]
    )
    return bool(pixels) and pixels.count(b"\xff") == len(pixels)


def compose(scene):
    take = read(scene / "take.json")
    layout = read(scene / "layout.json")
    speech = read(scene / "voice.json")
    name = scene.name
    if name != take["id"] or " ".join(bit["line"] for bit in speech) != take["voice"]:
        raise ValueError(f"Stale narration or scene data at {name}. Run stage.mjs and narrate.py again.")
    length = max(0.5, take["ms"] / 1000)
    # Preserve event order and all verification steps. Scale long captures
    # so a slow local renderer or a network pause doesn't dominate playback.
    words = sum(s["seconds"] for s in speech) + (len(speech) - 1) * 0.21
    count = math.ceil(max(length / 1.55 + 0.5, words + 0.96) * FPS)
    seconds = count / FPS
    duration = min(seconds - 0.62, length * 1.55)
    scale = duration / length
    intro = min(0.65, (seconds - words) * 0.32)
    start = round(intro * RATE)
    sound = np.zeros(count * SEC)
    cues = []
    for bit in speech:
        data, rate = sf.read(bit["file"])
        assert rate == RATE and len(data) + start <= len(sound)
        sound[start : start + len(data)] = data
        cues.append((start / RATE - 0.07, (start + len(data)) / RATE + 0.11, sublines(bit["line"])))
        start += len(data) + round(0.21 * RATE)
    sf.write(scene / "voice.wav", sound, RATE)
    subs = """[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080
WrapStyle: 2
ScaledBorderAndShadow: yes
[V4+ Styles]
Format: Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding
Style: Narrator,Inter,34,&H00F9F9FF,&H00FFFFFF,&H00172949,&H00172949,0,0,0,0,100,100,0,0,1,0,0,5,0,0,0,1
[Events]
Format: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text
"""
    for a, b, content in cues:
        text = content.replace("\n", "\\N")
        subs += (
            "Dialogue: 0,"
            + clock(a, "ass")
            + ","
            + clock(b, "ass")
            + ",Narrator,,0,0,0,,{\\pos(960,1032)}"
            + text
            + "\n"
        )
    (scene / "lines.ass").write_text(subs)

    dest = scene / "clip.mp4"
    fingerprint = hashlib.sha256()
    for source in ("take.json", "layout.json", "voice.json", "stage.png", "lines.ass"):
        fingerprint.update((scene / source).read_bytes())
    fingerprint.update(Path(__file__).read_bytes())
    fingerprint.update((ROOT / "type/Inter.ttf").read_bytes())
    fingerprint.update(str((scene / "take.json").stat().st_mtime_ns).encode())
    stamp = scene / "edited"
    if dest.exists() and stamp.exists() and stamp.read_text() == fingerprint.hexdigest():
        return take, count, cues

    inputs = []
    filters = [f"color=c=0x0a1a32:s={W}x{H}:r={FPS},format=yuv420p[bed0]"]
    for slot, (screen, position) in enumerate(zip(take["panes"], layout, strict=True)):
        # FFmpeg image demuxers use a 1/25 time base here. Quantize by
        # absolute clock so rounding cannot accumulate on a two-device take.
        frames = {}
        shots = screen["frames"]
        for index, item in enumerate(shots):
            # Hold the previous image for the blank's duration. Keep both
            # endpoints and the original timestamps of all other frames.
            if 0 < index < len(shots) - 1 and blank_transition(scene / item["file"]):
                continue
            ms = item["ms"]
            tick = round(ms / 1000 * FPS * scale)
            frames[tick] = item["file"]
        ticks = sorted(frames)
        lines = ["ffconcat version 1.0"]
        for i, tick in enumerate(ticks):
            end = ticks[i + 1] if i + 1 < len(ticks) else count
            lines.extend(["file " + frames[tick], f"duration {(end - tick) / FPS:.5f}"])
        lines.append("file " + frames[ticks[-1]])
        camera = scene / f"camera{slot}.txt"
        camera.write_text("\n".join(lines) + "\n")
        # CDP can deliver the first and last stills at a different pixel
        # density from the screencast. A filter graph reset at either switch
        # drops the static frame and other camera. Let scale handle the resize.
        inputs += [
            "-threads",
            "1",
            "-reinit_filter",
            "0",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            str(camera),
        ]
        w, h, x, y = [position[key] for key in ("w", "h", "x", "y")]
        filters.append(
            f"[{slot}:v]scale={w}:{h}:flags=lanczos:in_range=full:out_range=tv:out_color_matrix=bt709,setsar=1,format=yuv420p[p{slot}]"
        )
        filters.append(f"[bed{slot}][p{slot}]overlay={x}:{y}:repeatlast=1[bed{slot + 1}]")
    n = len(take["panes"])
    inputs += ["-threads", "1", "-i", str(scene / "stage.png")]
    filters += [
        f"[{n}:v]format=yuva420p[frame]",
        f"[bed{n}][frame]overlay=0:0:repeatlast=1,ass=scenes/{name}/lines.ass:fontsdir=type,format=yuv420p[finished]",
    ]
    args = [
        *inputs,
        "-filter_complex_threads",
        "3",
        "-filter_complex",
        ";".join(filters),
        "-map",
        "[finished]",
        "-frames:v",
        str(count),
        "-an",
        "-c:v",
        "libx264",
        "-threads",
        "5",
        "-preset",
        "slow",
        "-crf",
        "18",
        "-g",
        "225",
        "-pix_fmt",
        "yuv420p",
        "-colorspace",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_primaries",
        "bt709",
        "-video_track_timescale",
        "25000",
        str(dest),
    ]
    run(args, scene / "video.log")
    probe = subprocess.check_output(
        [
            "ffprobe",
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_frames",
            "-of",
            "csv=p=0",
            dest,
        ],
        text=True,
    )
    if int(probe.strip()) != count:
        raise RuntimeError(f"Missing frames at {name}")
    print(f"{name}   {seconds:5.2f}s   {take['topic']}", flush=True)
    stamp.write_text(fingerprint.hexdigest())
    return take, count, cues


def mux(parts, basename):
    files, subs, chapters, index = ["ffconcat version 1.0"], [], [], []
    tick = 0
    with wave.open(str(OUTPUT / "voice.wav"), "wb") as audio:
        audio.setparams((1, 2, RATE, 0, "NONE", ""))
        for take, count, cues in parts:
            start = tick / FPS
            name = take["id"]
            if not chapters or chapters[-1][0] != take["chapter"]:
                chapters.append((take["chapter"], take["title"], start))
            files.append("file ../scenes/" + name + "/clip.mp4")
            with wave.open(str(ROOT / "scenes" / name / "voice.wav"), "rb") as track:
                assert track.getnframes() == count * SEC
                audio.writeframes(track.readframes(track.getnframes()))
            index.append(
                {
                    "at": clock(start, "chapter"),
                    "time": start,
                    "duration": count / FPS,
                    "scene": name,
                    "chapter": take["title"],
                    "topic": take["topic"],
                    "voice": take["voice"],
                }
            )
            for a, b, line in cues:
                # A line break inside a word changes the searchable transcript.
                content = textwrap.fill(
                    line.replace("\n", " "), width=58, break_long_words=False, break_on_hyphens=False
                )
                subs.append(f"{len(subs) + 1}\n{clock(start + a)} --> {clock(start + b)}\n{content}\n")
            tick += count
    print(
        f"{len(parts)} scenes, {len(chapters)} chapter{'s' if len(chapters) != 1 else ''}, {clock(tick / FPS, 'chapter')}",
        flush=True,
    )
    title = {
        "music-demo": "SQLite across apps",
        "host-demo": "Hosting, sign-in and service accounts",
        "apps-demo": "Native apps and account namespaces",
        "office-demo": "Documents, spreadsheets and presentations",
        "scale-demo": "File transfers, Office, realtime delivery and storage estimates",
    }.get(basename, "A self-hosted sync walkthrough")
    meta = [";FFMETADATA1", "title=Drive | " + title, "artist=Sync"]
    for i, (no, title, start) in enumerate(chapters):
        end = chapters[i + 1][2] if i + 1 < len(chapters) else tick / FPS
        meta += [
            "[CHAPTER]",
            "TIMEBASE=1/1000",
            f"START={round(start * 1000)}",
            f"END={round(end * 1000)}",
            f"title={no:02d}  {title}",
        ]
    (OUTPUT / "chapters.txt").write_text("\n".join(meta) + "\n")
    (OUTPUT / (basename + ".srt")).write_text("\n".join(subs))
    (OUTPUT / (basename + ".json")).write_text(json.dumps(index, indent=2, ensure_ascii=False))
    (OUTPUT / "edit.txt").write_text("\n".join(files) + "\n")
    run(
        [
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            "edit/edit.txt",
            "-i",
            "edit/voice.wav",
            "-i",
            "edit/chapters.txt",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map_metadata",
            "2",
            "-map_chapters",
            "2",
            "-c:v",
            "copy",
            "-filter:a",
            # loudnorm can return a partial block with a rounded timestamp.
            # Trim to the frame boundary and timestamp the exact sample count.
            "highpass=f=55,loudnorm=I=-16:LRA=9:TP=-1.5,aresample=48000,"
            f"apad=whole_len={tick * 48000 // FPS},atrim=end_sample={tick * 48000 // FPS},asetpts=N/SR/TB",
            "-ar",
            "48000",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-metadata:s:a:0",
            "language=eng",
            "-movflags",
            "+faststart",
            str(OUTPUT / (basename + ".mp4")),
        ],
        OUTPUT / "mux.log",
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--only", default="")
    parser.add_argument("--name", default="full-demo")
    parser.add_argument("--jobs", type=int, default=3)
    args = parser.parse_args()
    scenes = [
        f.parent
        for f in sorted(Path("scenes").glob("*/take.json"))
        if re.search(args.only, f.parent.name)
    ]
    if not scenes:
        raise RuntimeError("No scenes match this selection")
    if not args.only:
        if args.name not in CHAPTER_LENGTHS:
            parser.error("Choose a complete export from " + ", ".join(CHAPTER_LENGTHS))
        expected = [
            f"{ch:02d}-{n:02d}"
            for ch, count in enumerate(CHAPTER_LENGTHS[args.name], 1)
            for n in range(1, count + 1)
        ]
        actual = [scene.name for scene in scenes]
        if actual != expected:
            raise RuntimeError(f"Missing or unexpected scenes: {sorted(set(expected) ^ set(actual))}")
    elif args.name in CHAPTER_LENGTHS:
        parser.error("Use a different --name for a partial export")
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        parts = list(pool.map(compose, scenes))
    mux(parts, args.name)
