#!/usr/bin/env python3
"""Package Drive and optional native clients with their third-party notices."""

import argparse
import gzip
import hashlib
import io
import subprocess
import tarfile
import tempfile
from pathlib import Path

from third_party import ROOT, render_notices, run, rust_packages, web_packages

MACHINES = {"x86_64": 62, "aarch64": 183}
BINARIES = ("drive", "fsync", "fsync-service")
SAMPLE = "drive/tests/data/Music.sqlite"
SOURCES = ("Cargo.toml", "Cargo.lock", "Dockerfile.drive", "LICENSE.md", "drive.sh", "crates", "drive", "scripts")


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


def changes():
    """List edits to the files that end up in the executables or the archive."""
    # The archive takes its sample from Git, so a local copy may be open.
    return run("git", "status", "--porcelain", "--", *SOURCES, f":(exclude){SAMPLE}")


def build_info(directory):
    """Read the compiler and revision that Dockerfile.drive exports with a build."""
    path = directory / "BUILD-INFO.txt"
    if not path.is_file():
        raise ValueError(f"missing {path}, export the build again from Dockerfile.drive")
    info = dict(line.split(" ", 1) for line in path.read_text().splitlines())
    head = run("git", "rev-parse", "HEAD")
    if info["revision"] != head:
        raise ValueError(f"executables come from revision {info['revision']}, this checkout is {head}")
    if edits := changes():
        raise ValueError(f"commit or remove local changes and build again\n{edits}")
    return info


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("arch", choices=MACHINES)
    cli.add_argument("executable", type=Path)
    cli.add_argument("--out", type=Path, default=ROOT / "target")
    cli.add_argument("--include-clients", action="store_true",
                     help="also package fsync and fsync-service from the same directory")
    args = cli.parse_args(argv)
    interpreter = (
        b"/lib64/ld-linux-x86-64.so.2" if args.arch == "x86_64" else b"/lib/ld-linux-aarch64.so.1"
    )
    try:
        info = build_info(args.executable.parent)
    except ValueError as error:
        cli.error(str(error))
    version = info["revision"]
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
    readme = Path(__file__).with_name("drive-quickstart.txt").read_text()
    if args.include_clients:
        readme += "\n" + Path(__file__).with_name("sync-clients.txt").read_text()
    files = {
        **programs,
        "LICENSE.md": (ROOT / "LICENSE.md").read_bytes(),
        # A user may have opened and edited the working copy in a SQLite app.
        # Ship only the synthetic sample from the recorded source revision.
        "Music.sqlite": subprocess.check_output(["git", "show", f"{version}:{SAMPLE}"], cwd=ROOT),
        "THIRD-PARTY.txt": inventory(args.arch, args.include_clients),
        # The library terms from the compiler that built these executables.
        "RUST-LIBRARY.html": args.executable.with_name("RUST-LIBRARY.html").read_bytes(),
        "README.txt": readme.replace("@ARCH@", args.arch).replace("@REVISION@", version)
        .replace("@RUSTC@", info["rustc"]).encode(),
    }
    files["SHA256SUMS"] = "".join(
        f"{sha(data)}  {name}\n" for name, data in sorted(files.items())
    ).encode()
    args.out.mkdir(parents=True, exist_ok=True)
    prefix = "sync" if args.include_clients else "drive"
    archive(args.out, f"{prefix}-linux-{args.arch}", files)


if __name__ == "__main__":
    main()
