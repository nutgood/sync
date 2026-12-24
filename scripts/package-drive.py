#!/usr/bin/env python3
"""Package Drive and optional native clients with their third-party notices."""

import argparse
import gzip
import hashlib
import io
import json
import subprocess
import tarfile
import tempfile
from pathlib import Path

from third_party import ROOT, render_notices, run, rust_packages

WEB = ROOT / "drive"
MACHINES = {"x86_64": 62, "aarch64": 183}
BINARIES = ("drive", "fsync", "fsync-service")


def web_packages():
    packages = json.loads((WEB / "package-lock.json").read_text())["packages"]
    for name, info in packages.items():
        # PDF.js declares native optional canvas bindings for Node. No
        # platform binary or Node canvas adapter ships in the web build.
        if not name or info.get("dev") or name.startswith("node_modules/@napi-rs/canvas"):
            continue
        path = WEB / name
        pkg = json.loads((path / "package.json").read_text())
        if pkg["version"] != info["version"]:
            raise ValueError(f"Run npm ci in drive to restore {name}")
        yield (("npm ", pkg["name"], pkg["version"]), (pkg["license"], path))


def inventory(arch, clients):
    target = arch + "-unknown-linux-gnu"
    packages = dict(rust_packages("drive", target))
    if clients:
        packages.update(rust_packages("fsync-client-native", target, "--features", "oidc"))
    packages.update(rust_packages("fsync-web", "wasm32-unknown-unknown"))
    packages.update(web_packages())
    lines = [
        "Drive    Third-party notices",
        "",
        "The inventory covers all included programs and WebAssembly code, including",
        "build dependencies, and the application packages in the browser lockfile.",
        "Numbers refer to the shared texts below. See RUST-LIBRARY.html for the",
        "Rust standard library. Both builds include the SQLite amalgamation.",
    ]
    return render_notices(packages, lines)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def archive(dest, name, files):
    # Set the complete member list explicitly. A working server directory may
    # also contain credentials, logs and data, none of which should ship.
    with tempfile.TemporaryDirectory(dir=dest) as temp:
        out = Path(temp) / (name + ".tar.gz")
        with (
            out.open("wb") as file,
            gzip.GzipFile(filename="", mode="wb", fileobj=file, mtime=0) as gz,
            tarfile.open(mode="w|", fileobj=gz, format=tarfile.USTAR_FORMAT) as tar,
        ):
            for entry, data in sorted(files.items()):
                meta = tarfile.TarInfo(f"{name}/{entry}")
                meta.mode = 0o755 if entry in BINARIES else 0o644
                meta.size = len(data)
                tar.addfile(meta, io.BytesIO(data))
        final = out.replace(dest / out.name)
    print(sha(final.read_bytes()), final)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("arch", choices=MACHINES)
    cli.add_argument("executable", type=Path)
    cli.add_argument("--out", type=Path, default=ROOT / "target")
    cli.add_argument("--include-clients", action="store_true",
                     help="also package fsync and fsync-service from the same directory")
    args = cli.parse_args()
    interpreter = (
        b"/lib64/ld-linux-x86-64.so.2" if args.arch == "x86_64" else b"/lib/ld-linux-aarch64.so.1"
    )
    programs = {}
    for name in BINARIES if args.include_clients else ("drive",):
        path = args.executable if name == "drive" else args.executable.with_name(name)
        if not path.is_file():
            cli.error(f"missing executable {path}")
        exe = path.read_bytes()
        if exe[:6] != b"\x7fELF\x02\x01" or int.from_bytes(exe[18:20], "little") != MACHINES[args.arch]:
            cli.error(f"expected a 64-bit Linux {args.arch} binary at {path}")
        if b"/nix/store/" in exe or interpreter not in exe:
            cli.error(f"use the Debian standalone {name} binary from Dockerfile.drive")
        programs[name] = exe
    version = run("git", "rev-parse", "HEAD")
    rust = Path(run("rustc", "--print", "sysroot"))
    readme = Path(__file__).with_name("drive-quickstart.txt").read_text()
    if args.include_clients:
        readme += "\n" + Path(__file__).with_name("sync-clients.txt").read_text()
    files = {
        **programs,
        "LICENSE.md": (ROOT / "LICENSE.md").read_bytes(),
        # A user may have opened and edited the working copy in a SQLite app.
        # Ship only the synthetic sample from the recorded source revision.
        "Music.sqlite": subprocess.check_output(
            ["git", "show", f"{version}:drive/tests/data/Music.sqlite"], cwd=ROOT
        ),
        "THIRD-PARTY.txt": inventory(args.arch, args.include_clients),
        "RUST-LIBRARY.html": (rust / "share/doc/rust/COPYRIGHT-library.html").read_bytes(),
        "README.txt": readme.replace("@ARCH@", args.arch).replace("@REVISION@", version).encode(),
    }
    files["SHA256SUMS"] = "".join(
        f"{sha(data)}  {name}\n" for name, data in sorted(files.items())
    ).encode()
    args.out.mkdir(parents=True, exist_ok=True)
    prefix = "sync" if args.include_clients else "drive"
    archive(args.out, f"{prefix}-linux-{args.arch}", files)


if __name__ == "__main__":
    main()
