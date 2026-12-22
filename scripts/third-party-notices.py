#!/usr/bin/env python3
"""Collect the license notices of every crate linked into the Halfstep app.

Reads the license files that crates ship in Cargo's registry cache. Crates that
ship none use their repository's text from `packaging/licenses`, or the standard
Apache-2.0 text when their license offers it. Fails when a license is not on the
accepted list or a crate's text is missing, so a dependency update cannot drop a
notice. Without `--output` it only checks.
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
LICENSES = ROOT / "packaging" / "licenses"
TARGET = "aarch64-apple-darwin"
APP = "halfstep"

ACCEPTED = {
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSL-1.0",
    "CC0-1.0",
    "ISC",
    "LLVM-exception",
    "MIT",
    "MPL-2.0",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
}

# Repositories whose published crates omit their license file.
REPOSITORY_LICENSES = {
    "github.com/0xPlaygrounds/rig": "rig.txt",
    "github.com/DioxusLabs/taffy": "taffy.txt",
    "github.com/crabtalk/bezel": "bezel.txt",
    "github.com/longbridge/gpui-kit": "gpui-kit.txt",
    "github.com/longbridge/rust-i18n": "rust-i18n.txt",
    "github.com/lu-zero/simd_helpers": "simd_helpers.txt",
    "github.com/madsmtm/objc2": "objc2.txt",
    "github.com/sarah-quinones/pulp": "pulp.txt",
    "github.com/tree-sitter/tree-sitter-bash": "tree-sitter-bash.txt",
    "github.com/tree-sitter/tree-sitter-go": "tree-sitter-go.txt",
    "github.com/tree-sitter/tree-sitter-javascript": "tree-sitter-javascript.txt",
    "github.com/tree-sitter/tree-sitter-json": "tree-sitter-json.txt",
    "github.com/tree-sitter/tree-sitter-python": "tree-sitter-python.txt",
    "github.com/tree-sitter/tree-sitter-typescript": "tree-sitter-typescript.txt",
    "gitlab.redox-os.org/redox-os/seahash": "seahash.txt",
}

LICENSE_FILE = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
SOURCE_SUFFIXES = {".py", ".rs"}

INTRODUCTION = """\
# Third-party notices

Halfstep's own code is licensed under Apache-2.0; see LICENSE. The app also contains
the open-source software listed here, each under its own license. The source of every
crate is available from the crates.io page linked beside it.

Rust's standard library is covered by RUST_STANDARD_LIBRARY_COPYRIGHT.html in the same
folder as this file. SQLite is in the public domain.
"""


def linked_packages() -> list[dict]:
    """Return the external crates the app depends on, without build and test crates."""
    command = ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET]
    metadata = json.loads(subprocess.run(command, cwd=ROOT, check=True, stdout=subprocess.PIPE).stdout)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}

    pending = [id for id in metadata["workspace_members"] if packages[id]["name"] == APP]
    linked = set()

    while pending:
        id = pending.pop()
        if id in linked:
            continue

        linked.add(id)
        pending.extend(
            dependency["pkg"]
            for dependency in nodes[id]["deps"]
            if any(kind["kind"] is None for kind in dependency["dep_kinds"])
        )

    external = [packages[id] for id in linked if packages[id]["source"]]

    return sorted(external, key=lambda package: (package["name"], package["version"]))


def unaccepted_licenses(package: dict) -> set[str]:
    """Return the identifiers in a crate's license expression that need a review."""
    expression = package["license"] or "no license expression"
    identifiers = set(re.findall(r"[\w.+-]+", expression)) - {"AND", "OR", "WITH"}

    return identifiers - ACCEPTED


def license_texts(package: dict) -> list[str]:
    """Return the license texts for a crate, or nothing when none is known."""
    directory = pathlib.Path(package["manifest_path"]).parent
    files = sorted(
        path
        for path in directory.rglob("*")
        if LICENSE_FILE.match(path.name) and path.suffix not in SOURCE_SUFFIXES and path.is_file()
    )

    if not any(path.parent == directory for path in files):
        repository = re.sub(r"^https?://|(\.git)?/?$", "", package["repository"] or "")

        if repository in REPOSITORY_LICENSES:
            files.append(LICENSES / REPOSITORY_LICENSES[repository])
        elif "Apache-2.0" in (package["license"] or ""):
            files.append(LICENSES / "Apache-2.0.txt")
        else:
            return []

    return [path.read_text(encoding="utf-8", errors="replace").strip() for path in files]


def render(packages: list[dict], texts: dict[str, list[str]]) -> str:
    """Render the crate list, then each distinct license text with its crates."""
    crates = [
        f"- [{package['name']} {package['version']}]"
        f"(https://crates.io/crates/{package['name']}/{package['version']}): {package['license']}"
        for package in packages
    ]
    sections = [INTRODUCTION, "## Crates\n\n" + "\n".join(crates) + "\n", "## License texts\n"]

    for text, users in texts.items():
        fence = "`" * max([3, *(len(run) + 1 for run in re.findall(r"`+", text))])
        sections.append(f"### {', '.join(users)}\n\n{fence}text\n{text}\n{fence}\n")

    return "\n".join(sections)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=pathlib.Path, help="write the notices to this file")
    arguments = parser.parse_args()

    packages = linked_packages()
    users_by_text: dict[str, tuple[str, list[str]]] = {}
    problems = []

    for package in packages:
        name = f"{package['name']} {package['version']}"

        if unaccepted := unaccepted_licenses(package):
            problems.append(f"{name}: review license {', '.join(sorted(unaccepted))}")

        found = license_texts(package)
        if not any(found):
            problems.append(f"{name}: no license text; add one from {package['repository']} to {LICENSES.relative_to(ROOT)}")

        for text in found:
            _, users = users_by_text.setdefault(" ".join(text.split()), (text, []))
            if name not in users:
                users.append(name)

    if problems:
        print("\n".join(problems), file=sys.stderr)
        return 1

    if arguments.output:
        texts = {text: users for text, users in users_by_text.values() if text}
        arguments.output.write_text(render(packages, texts), encoding="utf-8")

    print(f"Third-party notices cover {len(packages)} crates.")

    return 0


if __name__ == "__main__":
    sys.exit(main())
