#!/usr/bin/env python3
"""Print the licenses of everything that is compiled into lg and lg-tui.

    python3 scripts/third-party-licenses.py <target triple>

The programs contain other people's code, whose licenses ask for a copy of
their text next to it. Uses only what cargo knows; run it from the repository.
"""

import json
import pathlib
import re
import subprocess
import sys

NAMES = re.compile(r"(licen[sc]e|copying|notice|unlicense|copyright)", re.IGNORECASE)
# What is in the embedded dashboard, which cargo does not know about.
WEB = pathlib.Path("crates/lg-daemon/licenses")


def texts(folder):
    for path in sorted(pathlib.Path(folder).iterdir()):
        if path.is_file() and NAMES.match(path.name) and path.suffix != ".rs":
            yield path.read_text(encoding="utf-8", errors="replace").strip()


def main():
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", sys.argv[1]]
        )
    )
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    waiting = [id for id in packages if packages[id]["name"] in ("lg-cli", "lg-tui")]
    used = set()
    while waiting:
        id = waiting.pop()
        if id in used:
            continue
        used.add(id)
        for dep in nodes[id]["deps"]:
            # Build and dev dependencies do not end up in the program.
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                waiting.append(dep["pkg"])

    by_text = {}
    missing = []
    for package in sorted((packages[id] for id in used), key=lambda p: (p["name"], p["version"])):
        if package["source"] is None:
            continue
        name = f'{package["name"]} {package["version"]} ({package["license"] or "see its license file"})'
        found = list(texts(pathlib.Path(package["manifest_path"]).parent))
        for text in found:
            by_text.setdefault(text, []).append(name)
        if not found:
            missing.append(f'{name}: {package["repository"] or "no repository"}')
    for path in sorted(WEB.iterdir()):
        text = path.read_text(encoding="utf-8").strip()
        by_text.setdefault(text, []).append(path.stem)

    print("LocalGarage contains the following software.\n")
    for text, names in sorted(by_text.items(), key=lambda item: item[1][0]):
        print("=" * 78)
        for name in names:
            print(name)
        print("-" * 78)
        print(text, end="\n\n")
    if missing:
        print("=" * 78)
        print("Distributed without a license file; the license is the one named here:\n")
        print("\n".join(missing))


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    main()
