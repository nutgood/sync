"""Collect versioned dependency notices for the native and browser packages."""

import json
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# These releases omit the license file in their Cargo/npm archives. The
# attributions come from the projects' MIT licenses or npm author metadata.
# Pin the version so each upgrade requires checking for an upstream file.
MIT = {
    "append-only-bytes 0.1.12": "Copyright (c) 2022 Zixuan Chen",
    "arref 0.1.0": "Copyright (c) 2022 Zixuan Chen",
    "generic-btree 0.10.9": "Copyright (c) 2023 Zixuan Chen",
    "loro-internal 1.21.2": "Copyright (c) 2023 Loro",
    "rsqlite-vfs 0.2.0": "Copyright (c) 2024 Spxg",
    "serde_columnar 0.3.14": "Copyright (c) 2022 Leonzhao",
    "serde_columnar_derive 0.3.7": "Copyright (c) 2022 Leonzhao",
    "is-reference 3.0.3": "Author: Rich Harris",
    "locate-character 3.0.0": "Author: Rich Harris",
    # The sources name the MIT option but the archives omit its text.
    "foundationdb 0.12.0": "Copyright 2018 foundationdb-rs developers",
    "foundationdb-gen 0.12.0": "Copyright 2018 foundationdb-rs developers",
    "foundationdb-macros 0.5.0": "Author: Pierre Zemb",
    "foundationdb-sys 0.12.0": "Copyright 2018 foundationdb-rs developers",
    "foundationdb-tuple 0.12.0": "Copyright 2018 foundationdb-rs developers",
    # An alias for the xml crate, which includes this license.
    "xml-rs 1.0.0": "Copyright (c) 2014 Vladimir Matveev",
    # Both framework crates point to the workspace license and omit it
    # from their archives. Use its MIT option and the workspace author.
    # https://github.com/madsmtm/objc2/blob/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b/LICENSE.md
    "objc2-core-foundation 0.3.2": "Author: Mads Marquart",
    "objc2-system-configuration 0.3.2": "Author: Mads Marquart",
}

NOTICE = re.compile(r"(licen[cs]e|copying|notice|copyright)", re.IGNORECASE)
CODE = {".c", ".cjs", ".h", ".js", ".mjs", ".py", ".rs", ".svelte", ".ts"}


def run(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def web_packages():
    web = ROOT / "drive"
    packages = json.loads((web / "package-lock.json").read_text())["packages"]
    for name, info in packages.items():
        # PDF.js declares native optional canvas bindings for Node. No
        # platform binary or Node canvas adapter ships in the web build.
        if not name or info.get("dev") or name.startswith("node_modules/@napi-rs/canvas"):
            continue
        path = web / name
        pkg = json.loads((path / "package.json").read_text())
        if pkg["version"] != info["version"]:
            raise ValueError(f"Run npm ci in drive to restore {name}")
        yield (("npm ", pkg["name"], pkg["version"]), (pkg["license"], path))


def rust_packages(package, target, *features):
    # Optional dependencies only appear in the metadata with their features.
    options = ("--locked", "--format-version=1", "--filter-platform", target, *features)
    metadata = json.loads(run("cargo", "metadata", *options))["packages"]
    packages = {(p["name"], p["version"]): p for p in metadata}
    tree = run(
        "cargo",
        "tree",
        "--locked",
        "--target",
        target,
        "-p",
        package,
        *features,
        "--edges",
        "normal,build",
        "--prefix",
        "none",
        "--format",
        "{p}",
    )
    for line in tree.splitlines():
        name, version, *_ = line.split()
        p = packages[name, version.removeprefix("v")]
        if p["source"]:
            yield (("Rust", name, p["version"]), (p["license"], Path(p["manifest_path"]).parent))


def is_notice(file):
    """Match a license text at any depth, or any file in a license directory."""
    # Lucide has an icon named copyright.js, and docNoticeRole.js is code.
    if file.suffix.lower() in CODE or "node_modules" in file.parts:
        return False
    return any(NOTICE.match(part) for part in file.parts)


def licenses(package, path):
    docs = {}
    # Bundled code carries its own terms next to the source. For example,
    # loro-internal, regex-syntax and ring each compile files from elsewhere.
    for file in sorted(path.rglob("*")):
        name = file.relative_to(path)
        if is_notice(name) and file.is_file():
            docs[name] = file.read_text(encoding="utf-8").strip()
    # A nested license covers only its own directory. The package itself still
    # needs terms from the top level or from the reviewed list.
    if not any(len(name.parts) == 1 or NOTICE.match(name.parts[0]) for name in docs):
        if package in MIT:
            terms = Path(__file__).with_name("drive-MIT.txt").read_text()
            docs["MIT"] = terms.replace("@ATTRIBUTION@", MIT[package]).strip()
        elif package == "saxes 6.0.0":
            # npm omits the license, including the notices inherited from sax.
            # https://github.com/lddubeau/saxes/blob/211fa0ebec9b628affc09219199639887174bfc3/LICENSE
            docs["LICENSE"] = (ROOT / "scripts/notices/saxes-6.0.0.txt").read_text().strip()
        else:
            raise ValueError(f"Missing notices for {package}")
    return docs


def rust_library():
    """Read the standard library notices for the active Rust toolchain."""
    sysroot = Path(run("rustc", "--print", "sysroot"))
    return (sysroot / "share/doc/rust/COPYRIGHT-library.html").read_bytes()


def render_notices(packages, introduction):
    lines = [
        *introduction,
        "",
        "The upstream Rust package sources can be fetched by name and version.",
        "For the MPL components linked here, the exact source archives are",
        *[
            f"https://static.crates.io/crates/{name}/{name}-{version}.crate"
            for (kind, name, version), (license_id, _) in sorted(packages.items())
            if kind == "Rust" and "MPL-" in (license_id or "")
        ],
        "",
    ]
    texts = {}
    for (kind, name, version), (spdx, path) in sorted(packages.items()):
        package = f"{name} {version}"
        lines.append(f"{kind}  {package}    {spdx}")
        refs = []
        for file, content in licenses(package, path).items():
            number = texts.setdefault(content, len(texts) + 1)
            refs.append(f"{file} [{number}]")
        lines.append("  " + ", ".join(refs))
    for body, number in texts.items():
        lines += ["", f"[{number}]", "", body]
    return ("\n".join(lines) + "\n").encode()
