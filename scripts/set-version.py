#!/usr/bin/env python3
"""Set the version of every workspace package, in Cargo.toml and Cargo.lock.

Usage: scripts/set-version.py <version>      (a leading "v" is ignored)

Used by the Dockerfile for release builds (the VERSION build argument).
A script of our own rather than the third-party `cargo set-version` tool: the
image ships a setuid-root binary, so its build should install as few unpinned
tools as possible. Cargo.lock is updated too (only the workspace's own entries, the
ones without a `source`), so the build can use `cargo install --locked`.

Run it from the workspace root. It needs only Python and `cargo metadata`
(no network).
"""

import json
import re
import subprocess
import sys
from pathlib import Path

SEMVER = re.compile(r"^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$")


def workspace_packages() -> list[tuple[str, Path]]:
    """(name, manifest path) of each workspace member."""
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [(p["name"], Path(p["manifest_path"])) for p in json.loads(out)["packages"]]


def set_manifest_version(manifest: Path, version: str) -> None:
    """Replace `version = "..."` in the manifest's [package] table."""
    lines = manifest.read_text().splitlines(keepends=True)
    table = None
    for i, line in enumerate(lines):
        header = re.match(r"^\s*\[([^\]]+)\]\s*$", line)
        if header:
            table = header.group(1).strip()
            continue
        if table == "package" and re.match(r"^\s*version\s*=", line):
            lines[i] = f'version = "{version}"\n'
            manifest.write_text("".join(lines))
            return
    sys.exit(f"{manifest}: no version in [package]")


def set_lock_versions(lock: Path, names: set[str], version: str) -> None:
    """Replace the version of the workspace's own entries in Cargo.lock."""
    blocks = lock.read_text().split("\n[[package]]\n")
    found = set()
    for i, block in enumerate(blocks[1:], start=1):
        name = re.search(r'^name = "([^"]+)"$', block, re.M)
        if name and name.group(1) in names and not re.search(r"^source = ", block, re.M):
            blocks[i] = re.sub(r'^version = "[^"]*"$', f'version = "{version}"', block, count=1, flags=re.M)
            found.add(name.group(1))
    missing = names - found
    if missing:
        sys.exit(f"{lock}: no entries for {sorted(missing)}")
    lock.write_text("\n[[package]]\n".join(blocks))


def main() -> None:
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    version = sys.argv[1].removeprefix("v")
    if not SEMVER.match(version):
        sys.exit(f"not a semantic version: {sys.argv[1]!r}")
    packages = workspace_packages()
    for _, manifest in packages:
        set_manifest_version(manifest, version)
    set_lock_versions(Path("Cargo.lock"), {name for name, _ in packages}, version)
    print(f"version set to {version} for {', '.join(n for n, _ in packages)}")


if __name__ == "__main__":
    main()
