#!/usr/bin/env python3
"""Verify native KineForge artifacts and replay a device-free training session."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile


CHECKSUM_LINE = re.compile(r"([0-9a-f]{64})  ([a-zA-Z0-9_.+-]+)")


def verify(directory, suffixes):
    expected_artifacts = set()
    for suffix in suffixes:
        paths = list(directory.glob(f"*{suffix}"))
        if len(paths) != 1:
            raise ValueError(f"expected exactly one {suffix} artifact")
        expected_artifacts.add(paths[0])
    if set(directory.iterdir()) != expected_artifacts | {directory / "SHA256SUMS"}:
        raise ValueError("unexpected entries in the artifact directory")
    for path in directory.iterdir():
        if not path.is_file() or path.is_symlink():
            raise ValueError(f"expected a regular file: {path.name}")

    listed = set()
    for line in (directory / "SHA256SUMS").read_text(encoding="ascii").splitlines():
        match = CHECKSUM_LINE.fullmatch(line)
        if not match:
            raise ValueError(f"invalid checksum line: {line!r}")
        digest, name = match.groups()
        path = directory / name
        if path not in expected_artifacts or path in listed:
            raise ValueError(f"unexpected or duplicate checksum entry: {name}")
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(f"checksum mismatch: {name}")
        listed.add(path)
    if listed != expected_artifacts:
        raise ValueError("SHA256SUMS must cover every artifact")
    print(f"Verified SHA-256 for {len(listed)} artifacts.", flush=True)
    return sorted(listed - set(directory.glob("*.sbom.cdx.json")))


def smoke_programs(cli, trainer, scratch, *, env=None):
    for name, command in (("kf-cli", cli), ("kf-trainer", trainer)):
        output = subprocess.run([*command, "--help"], cwd=scratch, env=env, check=True, timeout=30,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                text=True, encoding="utf-8").stdout
        if name not in output:
            raise ValueError(f"unexpected --help output from packaged {name}: {output!r}")
    recording = scratch / "scripted"
    subprocess.run([*trainer, "--synthetic", recording], cwd=scratch, env=env, check=True, timeout=60)
    replay(cli, recording, scratch, env)


def replay(cli, recording, scratch, env):
    logs = list(recording.glob("sessions/*/raw.kflog"))
    if len(logs) != 1:
        raise ValueError(f"expected one scripted session, found {len(logs)}")
    for action in ("validate", "replay"):
        subprocess.run([*cli, action, logs[0].parent], cwd=scratch, env=env, check=True, timeout=60)


def smoke_extracted_programs(root, scratch):
    extension = ".exe" if sys.platform == "win32" else ""
    programs = []
    for name in ("kf-cli", "kf-trainer"):
        paths = list(root.rglob(f"{name}{extension}"))
        if len(paths) != 1 or not paths[0].is_file():
            raise ValueError(f"expected exactly one packaged {name}{extension}")
        programs.append([paths[0]])
    smoke_programs(*programs, scratch)


def smoke_deb_install(artifact, scratch):
    cli, trainer = Path("/usr/bin/kf-cli"), Path("/usr/bin/kf-trainer")
    installed = subprocess.run(["dpkg-query", "-W", "-f=${db:Status-Status}", "kineforge"],
                               capture_output=True, text=True, check=False, timeout=30)
    if installed.stdout == "installed" or cli.exists() or trainer.exists():
        raise ValueError("a clean runner is needed to test the .deb install")
    try:
        subprocess.run(["sudo", "-n", "apt-get", "install", "-y", "--no-install-recommends", artifact],
                       check=True, timeout=180)
        smoke_programs([cli], [trainer], scratch)

        drivers = list(Path("/usr/share/vulkan/icd.d").glob("lvp_icd*.json"))
        if len(drivers) != 1:
            raise ValueError("expected one Mesa Lavapipe driver manifest")
        runtime = scratch / "runtime"
        runtime.mkdir(mode=0o700)
        env = dict(os.environ, VK_DRIVER_FILES=str(drivers[0]), WGPU_BACKEND="vulkan",
                   XDG_RUNTIME_DIR=str(runtime))
        env.pop("WAYLAND_DISPLAY", None)
        env.pop("WAYLAND_SOCKET", None)
        recording = scratch / "rendered"
        subprocess.run(["timeout", "--kill-after=5s", "90s", "xvfb-run", "-a", "-s",
                        "-screen 0 1280x720x24 -nolisten tcp", trainer, "--benchmark", "2", recording],
                       cwd=scratch, env=env, check=True, timeout=105)
        replay([cli], recording, scratch, env)
    finally:
        subprocess.run(["sudo", "-n", "dpkg", "--remove", "kineforge"], check=True, timeout=90)


def smoke_msi_install(artifact, scratch):
    root = Path(os.environ.get("ProgramW6432") or os.environ["ProgramFiles"]) / "KineForge"
    if root.exists():
        raise ValueError("a clean runner is needed to test the MSI install")
    options = [artifact, "/qn", "/norestart"]
    installed = False
    try:
        subprocess.run(["msiexec.exe", "/i", *options], check=True, timeout=120)
        installed = True
        smoke_extracted_programs(root, scratch)
    finally:
        uninstalled = subprocess.run(["msiexec.exe", "/x", *options], check=False, timeout=120)
        # A failed or interrupted installation may leave no product to uninstall.
        if installed or root.exists() or uninstalled.returncode != 1605:
            uninstalled.check_returncode()
        if any((root / name).exists() for name in ("kf-cli.exe", "kf-trainer.exe")):
            raise ValueError("MSI uninstall left an installed executable")


def smoke(artifact, install):
    with tempfile.TemporaryDirectory(prefix="kf-package-smoke-") as temp:
        scratch = Path(temp).resolve()
        root = scratch / "contents"
        root.mkdir()
        if artifact.suffix == ".AppImage":
            smoke_programs([artifact, "--cli"], [artifact], scratch,
                           env=dict(os.environ, APPIMAGE_EXTRACT_AND_RUN="1"))
        elif install and artifact.suffix == ".deb":
            smoke_deb_install(artifact, scratch)
        elif install and artifact.suffix == ".msi":
            smoke_msi_install(artifact, scratch)
        elif artifact.suffix == ".dmg":
            subprocess.run(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", root, artifact], check=True)
            try:
                if install:
                    app = scratch / "Applications" / "KineForge.app"
                    app.parent.mkdir()
                    subprocess.run(["ditto", root / "KineForge.app", app], check=True, timeout=60)
                else:
                    smoke_extracted_programs(root, scratch)
            finally:
                subprocess.run(["hdiutil", "detach", root], check=True)
            if install:
                subprocess.run(["plutil", "-lint", app / "Contents" / "Info.plist"], check=True, timeout=30)
                smoke_extracted_programs(app, scratch)
        else:
            if artifact.suffix == ".deb":
                subprocess.run(["dpkg-deb", "--extract", artifact, root], check=True)
            elif artifact.suffix == ".msi":
                subprocess.run(["msiexec.exe", "/a", artifact, f"TARGETDIR={root}", "/qn", "/norestart"], check=True)
            elif artifact.suffix == ".zip" and sys.platform == "darwin":
                subprocess.run(["ditto", "-x", "-k", artifact, root], check=True)
            elif artifact.suffix == ".zip":
                with zipfile.ZipFile(artifact) as archive:
                    archive.extractall(root)
            else:
                with tarfile.open(artifact, "r:gz") as archive:
                    archive.extractall(root, filter="data")
            smoke_extracted_programs(root, scratch)
    print(f"Help, scripted session validation, and bit-identical replay passed for {artifact.name}.", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory of staged release artifacts")
    parser.add_argument("--msi", action="store_true", help="also require the Windows MSI")
    parser.add_argument("--appimage", action="store_true", help="also require and run the Linux AppImage")
    parser.add_argument("--install", action="store_true", help="test native installers on a disposable runner")
    args = parser.parse_args()
    suffixes = {
        "linux": [".tar.gz", ".deb"],
        "darwin": [".zip", ".dmg"],
        "win32": [".zip"],
    }.get(sys.platform)
    if suffixes is None or (args.msi and sys.platform != "win32"):
        parser.error("requires a supported native host and --msi applies only on Windows")
    if args.appimage and sys.platform != "linux":
        parser.error("--appimage applies only on Linux")
    if args.install and sys.platform == "win32" and not args.msi:
        parser.error("--install requires --msi on Windows")
    if args.msi:
        suffixes.append(".msi")
    if args.appimage:
        suffixes.append(".AppImage")
    try:
        for artifact in verify(args.directory.resolve(), [*suffixes, ".sbom.cdx.json"]):
            smoke(artifact, args.install)
    except (OSError, ValueError, subprocess.SubprocessError, tarfile.TarError, zipfile.BadZipFile) as error:
        parser.exit(1, f"smoke-package: {error}\n")


if __name__ == "__main__":
    main()
