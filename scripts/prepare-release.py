#!/usr/bin/env python3
"""Stage desktop downloads with checksums."""

import hashlib
import os
import shutil
import subprocess
from pathlib import Path


def prepare(source: Path, destination: Path, version: str) -> None:
    deb_version = version.replace("-", "~", 1)
    # GitHub rewrites '~' in asset filenames. Normalize before checksumming;
    # the package's internal Debian version keeps '~' for prerelease ordering.
    deb_filename_version = deb_version.replace("~", ".")
    packages = [
        ("linux", "rustmail.AppImage", f"rustmail-{version}-linux-x64.AppImage"),
        ("linux", f"rustmail_{deb_version}_amd64.deb", f"rustmail_{deb_filename_version}_amd64.deb"),
        ("rpm", "rustmail.rpm", f"rustmail-{version}-linux-x64.rpm"),
        ("flatpak", "rustmail.flatpak", f"rustmail-{version}-linux-x64.flatpak"),
        ("linux-arm64", "rustmail.AppImage", f"rustmail-{version}-linux-arm64.AppImage"),
        ("linux-arm64", f"rustmail_{deb_version}_arm64.deb", f"rustmail_{deb_filename_version}_arm64.deb"),
        ("rpm-arm64", "rustmail.rpm", f"rustmail-{version}-linux-arm64.rpm"),
        ("flatpak-arm64", "rustmail.flatpak", f"rustmail-{version}-linux-arm64.flatpak"),
        ("windows", "rustmail-windows-x64.zip", f"rustmail-{version}-windows-x64.zip"),
        ("windows", "rustmail-windows-x64-setup.exe", f"rustmail-{version}-windows-x64-setup.exe"),
        ("windows-arm64", "rustmail-windows-arm64.zip", f"rustmail-{version}-windows-arm64.zip"),
        ("windows-arm64", "rustmail-windows-arm64-setup.exe", f"rustmail-{version}-windows-arm64-setup.exe"),
        ("macos/arm64", "rustmail-macos-arm64.zip", f"rustmail-{version}-macos-arm64.zip"),
        ("macos/arm64", "rustmail-macos-arm64.dmg", f"rustmail-{version}-macos-arm64.dmg"),
        ("macos/x64", "rustmail-macos-x64.zip", f"rustmail-{version}-macos-x64.zip"),
        ("macos/x64", "rustmail-macos-x64.dmg", f"rustmail-{version}-macos-x64.dmg"),
    ]
    # Validate every input before copying anything; unrelated benchmark files
    # are intentionally excluded from the public downloads.
    selected = []
    for group, name, output_name in packages:
        matches = list((source / group).rglob(name))
        if len(matches) != 1 or not matches[0].is_file() or matches[0].stat().st_size == 0:
            raise ValueError(f"Expected exactly one nonempty {name}, found {len(matches)}")
        selected.append((matches[0], output_name))
    destination.mkdir()  # Refuse to mix new artifacts with a stale dist folder.
    for path, name in sorted(selected, key=lambda entry: entry[1]):
        output = destination / name
        shutil.copyfile(path, output)
    for arch in ("x64", "arm64"):
        name = f"rustmail-{version}-linux-{arch}.AppImage"
        url = f"https://github.com/btey/rustmail/releases/download/v{version}/{name}"
        subprocess.run(
            ["zsyncmake", "-e", "-u", url, "-f", name,
             "-o", str(destination / f"rustmail-linux-{arch}.AppImage.zsync"),
             str(destination / name)],
            check=True,
        )
    checksums = []
    for output in sorted(destination.iterdir()):
        with output.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        checksums.append(f"{digest}  {output.name}\n")
    (destination / "SHA256SUMS").write_text("".join(checksums), encoding="utf-8")


def release_notes(version: str) -> str:
    return (
        "Desktop builds for Linux and Windows x64 and arm64, and macOS Apple silicon and Intel. "
        "Linux testers can choose AppImage, Debian, Fedora RPM, or Flatpak.\n\n"
        "The x86_64 RPM supports Fedora 43 and 44. The same package is built "
        "on Fedora 43 and tested in clean containers on both releases, including "
        "PDF rendering and X11/Wayland startup. Other RPM distributions are not "
        "yet tested. Install it with `sudo dnf install ./rustmail-"
        f"{version}-linux-x64.rpm`; if a graphical installer reports a conflict, "
        "this command shows the dependency details.\n\n"
        "Gmail and Outlook sign-in require a bundled OAuth registration or your own "
        "keys in **Sign-in settings** on the welcome screen. IMAP/SMTP and JMAP "
        "do not require Google or Microsoft app keys. Provider policies still apply.\n\n"
        "Windows downloads are unsigned. macOS downloads are ad-hoc signed, "
        "not Developer ID signed or notarized; OS security prompts are expected. "
        "macOS requires version 14 or later. AppImages support external AppImage "
        "updaters; other updates are installed manually.\n\n"
        "Download the installer for your platform, or use a ZIP for manual "
        "installation. The preview Flatpak is a sideloaded bundle and does not "
        "receive Flathub updates yet; close-to-tray is disabled in that package. "
        "SHA256SUMS covers every download, and GitHub "
        "records signed build-provenance attestations."
    )


if __name__ == "__main__":
    version = os.environ["RELEASE_VERSION"]
    prepare(Path("release-assets"), Path("dist"), version)
    Path("release-notes.md").write_text(release_notes(version), encoding="utf-8")
