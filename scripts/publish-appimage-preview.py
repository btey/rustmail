#!/usr/bin/env python3
"""Move the preview AppImage update feed forward after a tagged release."""

import json
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def version_key(tag: str) -> tuple[int, int, int, int, int] | None:
    match = re.fullmatch(
        r"v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
        r"(?:-(alpha|beta|rc)\.([1-9]\d*))?",
        tag,
    )
    if not match:
        return None
    channel = {None: 3, "alpha": 0, "beta": 1, "rc": 2}[match.group(4)]
    return (*map(int, match.group(1, 2, 3)), channel, int(match.group(5) or 0))


def gh(*args: str) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(["gh", *args], capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(f"gh {' '.join(args[:2])} failed: {result.stderr.strip()}")
    return result


def publish(tag: str) -> None:
    current = version_key(tag)
    if current is None:
        raise ValueError(f"Invalid release tag: {tag}")
    releases = json.loads(gh("release", "list", "--limit", "1000", "--json", "tagName,isDraft").stdout)
    published = {
        release["tagName"]: version_key(release["tagName"])
        for release in releases
        if not release["isDraft"]
    }
    if tag not in published:
        raise ValueError(f"Published release {tag} was not found")
    if any(key is not None and key > current for key in published.values()):
        print(f"Leaving preview feed unchanged: a newer release than {tag} exists.")
        return

    with tempfile.TemporaryDirectory() as directory:
        gh("release", "download", tag, "--pattern", "*.AppImage.zsync", "--dir", directory)
        paths = [Path(directory) / f"rustmail-linux-{arch}.AppImage.zsync" for arch in ("x64", "arm64")]
        if not all(path.is_file() and path.stat().st_size for path in paths):
            raise ValueError(f"Release {tag} is missing AppImage update metadata")
        repo = os.environ["GH_REPO"]
        result = subprocess.run(
            ["gh", "api", f"repos/{repo}/releases/tags/appimage-preview"],
            capture_output=True, text=True,
        )
        if result.returncode:
            if "HTTP 404" not in result.stderr:
                raise RuntimeError(f"Could not inspect preview release: {result.stderr.strip()}")
            gh(
                "release", "create", "appimage-preview", "--target", os.environ["GITHUB_SHA"],
                "--prerelease", "--latest=false", "--title", "AppImage preview update feed",
                "--notes", "Update metadata for Rustmail preview AppImages. Download builds from the versioned releases.",
            )
        else:
            release = json.loads(result.stdout)
            if release["draft"] or not release["prerelease"]:
                raise ValueError("The AppImage preview feed must be a published prerelease")
        gh("release", "upload", "appimage-preview", *(str(path) for path in paths), "--clobber")
    print(f"Updated preview feed to {tag}.")


if __name__ == "__main__":
    publish(sys.argv[1])
