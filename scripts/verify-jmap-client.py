#!/usr/bin/env python3
"""Reconstruct the pinned jmap-client proxy patch."""

import hashlib
import io
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
PATCHES = ROOT / "patches/jmap-client"


def files(root):
    return {p.relative_to(root): p.read_bytes() for p in root.rglob("*") if p.is_file() and p.relative_to(root) != Path("Cargo.lock")}


def main():
    metadata = json.loads((PATCHES / "upstream.json").read_text())
    version = metadata["version"]
    url = f"https://static.crates.io/crates/jmap-client/jmap-client-{version}.crate"
    with urllib.request.urlopen(url, timeout=60) as response:
        archive = response.read()
    if hashlib.sha256(archive).hexdigest() != metadata["sha256"]:
        raise RuntimeError("jmap-client archive checksum differs from metadata")
    with tempfile.TemporaryDirectory(prefix="mail-jmap-") as tmp:
        tree = Path(tmp)
        with tarfile.open(fileobj=io.BytesIO(archive)) as source:
            prefix = f"jmap-client-{version}/"
            for member in source.getmembers():
                if (not member.isfile() or not member.name.startswith(prefix)
                        or ".." in Path(member.name).parts):
                    raise RuntimeError(f"Unsafe archive member: {member.name}")
                dest = tree / "crates/jmap-client" / member.name[len(prefix):]
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes(source.extractfile(member).read())
        subprocess.run(
            ["git", "apply", str(PATCHES / "0001-proxy.patch")], check=True, cwd=tree,
        )
        expected = files(tree / "crates/jmap-client")
        actual = files(ROOT / "crates/jmap-client")
        for name in sorted(expected.keys() | actual.keys()):
            if expected.get(name) != actual.get(name):
                raise RuntimeError(f"Vendored source differs: crates/jmap-client/{name}")

    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
    if manifest["patch"]["crates-io"]["jmap-client"] != {"path": "crates/jmap-client"}:
        raise RuntimeError("Missing local jmap-client patch")
    packages = tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
    candle = [p for p in packages if p["name"] == "jmap-client"]
    if len(candle) != 1 or candle[0]["version"] != version or "source" in candle[0]:
        raise RuntimeError("jmap-client must resolve to the local patch")
    print("jmap-client source checksum, compatibility patch, and lockfile verified.")


if __name__ == "__main__":
    main()
