"""Offline Kokoro narration. Run in the private DRIVE_FILM directory."""

import hashlib
import json
import os
import re
from pathlib import Path

import numpy as np
import onnxruntime as rt
import soundfile as sf
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont
from kokoro_onnx import Kokoro


def audio_text(sentence):
    words = {
        "PostgreSQL": "post gress cue ell",
        "CloudNativePG": "Cloud Native P G",
        "OpenID": "Open I D",
        "OIDC": "O I D C",
        "SQLite": "sequel lite",
        "SQL": "sequel",
        "Svelte": "svelt",
        "CRDTs": "C R D T's",
        "CRDT": "C R D T",
        "API": "A P I",
        "APIs": "A P I's",
        "SDK": "S D K",
        "JSON": "Jay son",
        "CBOR": "sea bore",
        "WebAssembly": "Web Assembly",
        "Wasm": "wazz um",
        "CSV": "C S V",
        "PDF": "P D F",
        "LibreOffice": "Lee-bruh Office",
        "OpenDocument": "Open Document",
        "NFS": "N F S",
        "BLOB": "blob",
        "ZIP": "zip",
        "ID": "I D",
        "IDs": "I D's",
        "Lago di Braies": "Lah go dee Bry ess",
        "WebSocket": "web socket",
        "WebSockets": "web sockets",
        "CLI": "C L I",
        "HTTP": "H T T P",
        "HTTPS": "H T T P S",
        "Loro": "Lorro",
        "UI": "U I",
        "ARM64": "arm sixty four",
        "UTF-8": "U T F eight",
        "MiB": "mebibytes",
        "GiB": "gibibytes",
        "URL": "U R L",
    }
    for src, spoken in words.items():
        sentence = re.sub(r"\b" + re.escape(src) + r"\b", spoken, sentence)
    return sentence.replace(" · ", ". ").replace("’", "'").replace("‑", "-")


def main():
    folder = Path("type")
    folder.mkdir(exist_ok=True)
    font = (
        Path(__file__).resolve().parent.parent
        / "node_modules/@fontsource-variable/inter/files/inter-latin-wght-normal.woff2"
    )
    base = TTFont(font, recalcTimestamp=False)
    base.flavor = None
    fixed = instantiateVariableFont(base, {"wght": 520})
    fixed.recalcTimestamp = False
    fixed.save(folder / "Inter.ttf")
    settings = rt.SessionOptions()
    settings.intra_op_num_threads = 4
    settings.inter_op_num_threads = 1
    settings.add_session_config_entry("session.intra_op.allow_spinning", "0")
    runtime = None
    cache = Path("voice")
    cache.mkdir(exist_ok=True)
    for file in sorted(Path("scenes").glob("*/take.json")):
        if not re.search(os.getenv("FILM_SCENES", ""), file.parent.name):
            continue
        scene = json.loads(file.read_text())
        speech = []
        # Record complete sentences, retain their exact lengths for captions.
        for line in re.split(r"(?<=[.!?])\s+", scene["voice"]):
            spoken = audio_text(line)
            key = hashlib.sha256(("af_heart 1.035 v1 " + spoken).encode()).hexdigest()
            path = cache / (key + ".wav")
            if not path.exists():
                if runtime is None:
                    runtime = Kokoro.from_session(
                        rt.InferenceSession(
                            "kokoro-v1.0.onnx", settings, providers=["CPUExecutionProvider"]
                        ),
                        "voices-v1.0.bin",
                    )
                samples, rate = runtime.create(spoken, voice="af_heart", speed=1.035, lang="en-us")
                assert rate == 24000 and np.isfinite(samples).all()
                audible = np.flatnonzero(np.abs(samples) > 0.006)
                assert len(audible) > 480, spoken
                samples = samples[max(0, audible[0] - 1300) : audible[-1] + 2100]
                sf.write(path, samples, rate)
            sec = sf.info(path).duration
            if not 0.3 < sec < 25:
                raise RuntimeError(f"Check the voice reading of {line!r}, {sec:.2f} seconds")
            speech.append({"file": str(path.resolve()), "line": line, "seconds": sec})
        (file.parent / "voice.json").write_text(json.dumps(speech))
        print(scene["id"], round(sum(bit["seconds"] for bit in speech), 2), flush=True)


if __name__ == "__main__":
    main()
